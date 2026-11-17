//! Offline export of recorded market evidence into observed training
//! sequences (audit A2). Never connects, authenticates or sends.
//!
//! The recording is replayed through the same [`Session`] and kernel the
//! live service runs (venue adapter, canonical book, health derivation),
//! with an [`ObservationTap`] recording each committed batch's signature
//! and content. After every batch the exporter applies the same gates, in
//! the same order, as the session's model ingestion (`observe_model`):
//! market inputs present and the book healthy; the release support;
//! the `delivered` projection; a strictly later clock; the batch signature
//! mapped by `batch_labels`. A batch that passes becomes one
//! [`Received`] record carrying the feature values the live kernel would
//! condition on ([`observed_values`]); the first one is the sequence's
//! prior. Missing/rejected evidence ends the estimation sequence; the next
//! sequence has an explicitly separate initial condition. This segmentation
//! does not claim a live posterior can recover or that missing history is empty.
//!
//! What the replay cannot reproduce, stated rather than approximated:
//! - Clock: the service hands the model its apply time (receive time plus
//!   queueing); the evidence WAL and the L2 recordings keep only the
//!   receive time, which the export uses for both.
//! - Flows: a public recording has no decisions, so every record is
//!   conditioned on the release's initial flow. That is the live flow only
//!   while the model has never decided (shadow/public runs). Recordings
//!   with private evidence are refused.
//! - Timer ticks (`tick_model`) are not recorded and not exported.
//! - Errors of the model's own likelihood (an unsupported label in a
//!   mode) need the model; scoring reports them, the export cannot.
//!
//! Synthetic and replayed data are not production evidence: a dataset says
//! what the recorded public feed looked like, not that any order would
//! have been filled.
use crate::{
    Result,
    execution::Binding,
    session::{ObservationTap, Session},
};
use mm_core::{
    contracts::{SupportDomain, delivered},
    engine::{Config, Engine},
    joint::{
        observed_training::{Received, Sequence},
        qvi::State as InformationState,
        qvi_runtime::{Feature, FeatureObservation, observed_values},
    },
    observation::{Content, Schema},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The observation half of a release: what the model would be bound to.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Immutable release origin; record times are seconds after this exact ns.
    pub time_origin_ns: u64,
    pub features: Vec<Feature>,
    /// One rule per feature, as `Binding::observation` must declare.
    pub observation: Vec<FeatureObservation>,
    /// Released prior before conditioning (hidden law, unobserved
    /// coordinates); its mode must be the execution mode of a flat book.
    pub initial: InformationState,
    pub initial_flow: String,
    pub support: SupportDomain,
    pub maximum_market_age_ns: u64,
    pub schema: Schema,
    /// Release mapping of signatures to labels. Absent: discovery export,
    /// every signature is its own label (to study which signatures occur
    /// before a mapping is released; not a release law).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_labels: Option<BTreeMap<String, Option<String>>>,
}
impl Spec {
    pub fn validate(&self) -> Result<()> {
        if self.observation.len() != self.features.len()
            || self.initial_flow.is_empty()
            || self.maximum_market_age_ns == 0
        {
            return Err(
                "export spec needs one observation rule per feature, a flow and a market age bound"
                    .into(),
            );
        }
        self.schema.validate()?;
        Ok(())
    }
}

/// What the dataset knows about one record besides the training fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Annotation {
    pub signature: String,
    pub content: Option<Content>,
    /// The official mark price at the record, in ticks (the reference
    /// every own order's mark-relative edge moves with).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_ticks: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Input {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    pub format: String,
    pub source_kind: String,
    pub symbol: String,
    pub inputs: Vec<Input>,
    pub spec_sha256: String,
    pub spec: Spec,
    pub sequences: Vec<Sequence>,
    /// Parallel to each sequence's `received`.
    pub annotations: Vec<Vec<Annotation>>,
    /// Records per signature (accepted batches).
    pub signatures: BTreeMap<String, u64>,
    /// Why sequences ended or batches were skipped, with counts.
    pub breaks: BTreeMap<String, u64>,
    /// Source lines/records replayed, and those the adapter refused.
    pub replayed: u64,
    pub refused: BTreeMap<String, u64>,
    pub caveats: Vec<String>,
}
pub const FORMAT: &str = "mm-training-dataset-v2";

pub struct Exporter {
    _dir: tempfile_dir::Dir,
    engine: Engine,
    session: Session,
    spec: Spec,
    current: Option<(Sequence, Vec<Annotation>)>,
    last_time: Option<f64>,
    sequences: Vec<Sequence>,
    annotations: Vec<Vec<Annotation>>,
    signatures: BTreeMap<String, u64>,
    breaks: BTreeMap<String, u64>,
    refused: BTreeMap<String, u64>,
    replayed: u64,
    last_receive_ns: u64,
}

/// A scratch directory for the replay kernel's own journal, removed on drop.
mod tempfile_dir {
    pub struct Dir(pub std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

impl Exporter {
    /// `scratch` must not exist; it holds the replay kernel's journal.
    pub fn new(
        binding: Binding,
        core: Config,
        spec: Spec,
        scratch: &std::path::Path,
    ) -> Result<Self> {
        spec.validate()?;
        std::fs::create_dir(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let dir = tempfile_dir::Dir(scratch.to_path_buf());
        let mut engine = Engine::create(&scratch.join("replay.wal"), core, 64 << 20)?;
        engine.set_journal_maximum_bytes(u64::MAX / 4)?;
        engine.set_group_commit(Some(mm_core::journal::GroupCommit {
            maximum_records: 65536,
            maximum_bytes: 64 << 20,
            maximum_age: std::time::Duration::from_secs(3600),
        }))?;
        let mut session = Session::new(binding, &engine)?;
        session.set_observation_tap(Some(ObservationTap {
            schema: spec.schema.clone(),
            batches: vec![],
        }));
        Ok(Self {
            _dir: dir,
            engine,
            session,
            spec,
            current: None,
            last_time: None,
            sequences: vec![],
            annotations: vec![],
            signatures: BTreeMap::new(),
            breaks: BTreeMap::new(),
            refused: BTreeMap::new(),
            replayed: 0,
            last_receive_ns: 0,
        })
    }
    fn clock(&mut self, receive_ns: u64) -> Result<()> {
        if receive_ns < self.last_receive_ns {
            return Err(format!(
                "receive clock moved backwards ({receive_ns} after {}): export each run separately",
                self.last_receive_ns
            ));
        }
        self.last_receive_ns = receive_ns;
        self.replayed += 1;
        Ok(())
    }
    /// One raw public message, applied at its receive time.
    pub fn public(&mut self, raw: &[u8], receive_ns: u64) -> Result<()> {
        self.public_provenance(raw, receive_ns, None, None)
    }
    fn public_provenance(
        &mut self,
        raw: &[u8],
        receive_ns: u64,
        connection: Option<u32>,
        wall_time_ns: Option<u64>,
    ) -> Result<()> {
        self.clock(receive_ns)?;
        if let Err(reason) = self.session.public_provenance_at(
            &mut self.engine,
            raw,
            receive_ns,
            receive_ns,
            connection,
            wall_time_ns,
        ) {
            count(&mut self.refused, &reason);
            self.end(&format!("rejected public evidence: {reason}"));
        }
        self.observe(receive_ns)
    }
    /// A public transport heartbeat.
    pub fn heartbeat(&mut self, receive_ns: u64) -> Result<()> {
        self.clock(receive_ns)?;
        if let Err(reason) =
            self.session
                .transport_at(&mut self.engine, false, receive_ns, receive_ns)
        {
            count(&mut self.refused, &reason);
        }
        self.observe(receive_ns)
    }
    /// One canonical frame (a synthetic or canonical source).
    pub fn canonical(&mut self, frame: mm_core::input::Frame) -> Result<()> {
        let receive_ns = frame.receive_ns;
        self.clock(receive_ns)?;
        if let Err(reason) = self.session.canonical(&mut self.engine, frame, receive_ns) {
            count(&mut self.refused, &reason);
        }
        self.observe(receive_ns)
    }
    /// The public connection ended: the book is invalid until a snapshot.
    pub fn disconnect(&mut self) -> Result<()> {
        self.session.disconnect(&mut self.engine, false)
    }
    /// A new recorded process/observation epoch; no missing interval is
    /// exported as silence and no live recovery qualification is inferred.
    pub fn restart(&mut self, reason: &str) -> Result<()> {
        self.end(reason);
        self.session.disconnect_public(&mut self.engine, reason)?;
        let tap = self.session.set_observation_tap(None);
        self.session = Session::new(self.session.binding.clone(), &self.engine)?;
        self.session.set_observation_tap(tap);
        Ok(())
    }
    fn end(&mut self, reason: &str) {
        count(&mut self.breaks, reason);
        if let Some((sequence, notes)) = self.current.take() {
            if sequence.received.is_empty() {
                count(&mut self.breaks, "sequence_without_records_dropped");
            } else {
                self.sequences.push(sequence);
                self.annotations.push(notes);
            }
        }
        self.last_time = None;
    }
    fn observe(&mut self, now_ns: u64) -> Result<()> {
        for batch in self.session.take_tapped() {
            if let Err(reason) = self.accept(&batch, now_ns) {
                self.end(&reason);
            }
        }
        Ok(())
    }
    /// The session's model-ingestion gates, in its order.
    fn accept(&mut self, batch: &crate::session::TappedBatch, now_ns: u64) -> Result<()> {
        if let Some(reason) = &batch.causal_gap {
            return Err(format!("causal history gap: {reason}"));
        }
        let state = self.engine.state();
        let inputs = state.reference_price.is_some()
            && state.official_mark.is_some()
            && match &state.system_health {
                Some(h) => h.book.is_healthy(now_ns),
                None => state.book.invalid.is_none(),
            };
        if !inputs {
            // Online: nothing is filtered, the posterior waits.
            self.end("market_inputs_unavailable");
            return Ok(());
        }
        self.spec.support.check(state)?;
        let received = delivered(
            state,
            self.spec.time_origin_ns,
            batch.apply_ns,
            &self.spec.support,
            self.spec.maximum_market_age_ns,
        )?;
        let features = observed_values(&self.spec.features, state, &received)?;
        let note = Annotation {
            signature: batch.signature.clone(),
            content: batch.content.clone(),
            mark_ticks: state
                .official_mark
                .as_ref()
                .map(|m| m.price_atoms as f64 / state.config.contract.units().tick as f64),
        };
        let Some((sequence, notes)) = &mut self.current else {
            self.current = Some((
                Sequence {
                    initial: self.spec.initial.clone(),
                    start: received.time,
                    received: vec![],
                    observation: self.spec.observation.clone(),
                    initial_features: features,
                },
                vec![],
            ));
            self.last_time = Some(received.time);
            count(&mut self.breaks, "prior");
            let _ = note;
            return Ok(());
        };
        let label = match &self.spec.batch_labels {
            None => Some(batch.signature.clone()),
            Some(map) => map
                .get(&batch.signature)
                .ok_or("received batch outside released observation schema")?
                .clone(),
        };
        // The same rule as the live filter (`belief_qvi::evidence_step`):
        // an event at the previous model time is a zero-time conditional
        // update; a zero interval without one carries nothing. Whether the
        // flow is scheduled is the model's to check when it scores.
        if let Some(last) = self.last_time
            && !mm_core::joint::belief_qvi::evidence_step(
                last,
                received.time,
                label.as_deref(),
                false,
            )?
        {
            return Ok(());
        }
        sequence.received.push(Received {
            end: received.time,
            flow: self.spec.initial_flow.clone(),
            label,
            features,
        });
        notes.push(note);
        *self.signatures.entry(batch.signature.clone()).or_default() += 1;
        self.last_time = Some(received.time);
        Ok(())
    }
    pub fn finish(
        mut self,
        source_kind: &str,
        symbol: &str,
        inputs: Vec<Input>,
    ) -> Result<Dataset> {
        self.end("end_of_recording");
        let spec_sha256 = crate::hash(&serde_json::to_vec(&self.spec).map_err(|e| e.to_string())?);
        Ok(Dataset {
            format: FORMAT.into(),
            source_kind: source_kind.into(),
            symbol: symbol.into(),
            inputs,
            spec_sha256,
            spec: self.spec,
            sequences: self.sequences,
            annotations: self.annotations,
            signatures: self.signatures,
            breaks: self.breaks,
            replayed: self.replayed,
            refused: self.refused,
            caveats: vec![
                "replayed public recording; not verified against a live venue as an order outcome".into(),
                "model clock is exact integer receive_ns minus the fixed spec.time_origin_ns, then converted to relative seconds; the export uses receive time for apply time".into(),
                "every record is conditioned on the release's initial flow (no decisions in a public recording)".into(),
            ],
        })
    }
}

/// Bytes read with their running hash.
pub struct Hashed<R> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
}
impl<R: std::io::Read> Hashed<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }
    pub fn finish(self, path: &str) -> Input {
        Input {
            path: path.into(),
            bytes: self.bytes,
            sha256: {
                let digest: [u8; 32] = self.hasher.finalize().into();
                mm_core::journal::hex(&digest)
            },
        }
    }
}
impl<R: std::io::Read> std::io::Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

/// Replays one `record_l2.py` source file (decompressed ndjson; see
/// tools/market-census/README.md "L2 录制"): data lines
/// `{"c","w","m","r"|"rs"}` of every recorded instrument, and marker lines
/// `{"mk": ...}`. Only messages of `symbol` (by `product_id`) and messages
/// without one (subscription events, heartbeats) are applied, as a live
/// subscription to that one instrument would receive. The receive clock is
/// the recorder's monotonic `m`. A connection change, `disconnect`, `gap`,
/// `resync`, `clock_jump` or `crashed` marker ends the book as a live
/// disconnect does; `stall` (receive times late by the stall) is counted.
pub fn replay_l2(
    exporter: &mut Exporter,
    reader: impl std::io::BufRead,
    symbol: &str,
    maximum_records: Option<u64>,
) -> Result<()> {
    let mut connection: Option<u64> = None;
    for line in reader.lines() {
        if maximum_records.is_some_and(|m| exporter.replayed >= m) {
            count(&mut exporter.breaks, "maximum_records_reached");
            break;
        }
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            // A truncated final line of a killed recorder.
            count(&mut exporter.refused, "unparsable recording line");
            continue;
        };
        let c = v["c"].as_u64();
        if let Some(marker) = v["mk"].as_str() {
            match marker {
                "disconnect" | "gap" | "resync" | "clock_jump" | "crashed" => {
                    exporter.disconnect()?;
                    count(&mut exporter.breaks, &format!("marker_{marker}"));
                }
                "stall" | "lag" | "stale" => {
                    count(&mut exporter.breaks, &format!("marker_{marker}"))
                }
                _ => {}
            }
            continue;
        }
        let Some(m) = v["m"].as_u64() else {
            count(
                &mut exporter.refused,
                "recording line without receive clock",
            );
            continue;
        };
        if connection.is_some() && c != connection {
            exporter.disconnect()?;
            count(&mut exporter.breaks, "connection_changed");
        }
        connection = c;
        let raw = match (&v["r"], v["rs"].as_str()) {
            (serde_json::Value::Null, Some(s)) => s.as_bytes().to_vec(),
            (r, _) if !r.is_null() => serde_json::to_vec(r).map_err(|e| e.to_string())?,
            _ => {
                count(&mut exporter.refused, "recording line without message");
                continue;
            }
        };
        let message = serde_json::from_slice::<serde_json::Value>(&raw).ok();
        let product = message
            .as_ref()
            .and_then(|r| r["product_id"].as_str().map(str::to_owned));
        if product.is_some_and(|p| p != symbol) {
            continue;
        }
        // A delta never revalidates an invalid book (only a snapshot does),
        // and production restarts the connection instead of feeding it more
        // deltas: committing one BookInvalid frame per delta until the
        // recorder's resubscription made long invalid stretches the
        // dominant export cost. Skipped, counted; the dataset is unchanged
        // (an unhealthy book yields no record either way).
        if exporter.engine.state().book.invalid.is_some()
            && message
                .as_ref()
                .is_some_and(|r| r["feed"].as_str() == Some("book"))
        {
            count(&mut exporter.breaks, "skipped_book_delta_while_invalid");
            continue;
        }
        exporter.public(&raw, m)?;
    }
    Ok(())
}

/// Replays a Binance USD-M recording (the `bn` and `bnm` source files of
/// one recorder run, decompressed) through [`crate::binance_recording`]:
/// merged by receive clock, one symbol, depth held until a REST snapshot
/// (production snapshot discipline), every message verbatim into the
/// session. A `/public` disconnect is a session disconnect; missed trades
/// (`/market` reconnect, aggregate id gap) end the sequence, since the
/// observation stream is incomplete there.
pub fn replay_binance(
    exporter: &mut Exporter,
    public: impl std::io::BufRead,
    market: impl std::io::BufRead,
    symbol: &str,
    maximum_records: Option<u64>,
) -> Result<crate::binance_recording::ReaderReport> {
    use crate::binance_recording::{Reader, Record};
    let mut reader = Reader::new(public, market, symbol);
    loop {
        if maximum_records.is_some_and(|m| exporter.replayed >= m) {
            count(&mut exporter.breaks, "maximum_records_reached");
            break;
        }
        let invalid = exporter.engine.state().book.invalid.is_some();
        let Some(record) = reader.next(invalid)? else {
            break;
        };
        match record {
            Record::Public {
                raw, receive_ns, ..
            } => exporter.public(&raw, receive_ns)?,
            Record::Disconnect { .. } => {
                exporter.disconnect()?;
                count(&mut exporter.breaks, "public_disconnect");
            }
            Record::MarketGap { reason, .. } => {
                exporter.restart(&format!("market_gap_{reason}"))?
            }
        }
    }
    Ok(reader.report)
}

/// Replays an evidence WAL of a public run (all segments in chain order,
/// as `evidence-report` reads them). Private records are refused: their
/// flows depend on decisions the evidence WAL does not hold.
pub fn replay_evidence_wal(
    exporter: &mut Exporter,
    wal: &std::path::Path,
    maximum_record_bytes: usize,
    maximum_records: Option<u64>,
) -> Result<Vec<Input>> {
    let mut inputs = Vec::new();
    let segments = crate::evidence_report::segments(wal)?;
    let last = segments.len().saturating_sub(1);
    let instrument = exporter
        .session
        .binding
        .contract
        .identity
        .instrument
        .clone();
    for (index, path) in segments.into_iter().enumerate() {
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        inputs.push(Input {
            path: path.display().to_string(),
            bytes: bytes.len() as u64,
            sha256: crate::hash(&bytes),
        });
        let mut reader = mm_core::journal::FileReader::open(&path, maximum_record_bytes)?;
        for record in reader.by_ref() {
            if maximum_records.is_some_and(|m| exporter.replayed >= m) {
                count(&mut exporter.breaks, "maximum_records_reached");
                return Ok(inputs);
            }
            let record = record?;
            let payload = &record.payload;
            if payload.get("Stopped").is_some() {
                exporter.restart("service_stopped")?;
                continue;
            }
            let Some(input) = payload.get("Input") else {
                continue;
            };
            let input: crate::stream::Record =
                serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
            if input.symbol != instrument
                || input.venue != exporter.session.binding.venue
                || input.environment != exporter.session.binding.environment
            {
                return Err("evidence record of another instrument than the export binding".into());
            }
            match input.kind.as_str() {
                "public" => {
                    if let Some(raw) = &input.raw {
                        exporter.public_provenance(
                            raw.as_bytes(),
                            input.receive_ns,
                            Some(input.connection),
                            input.wall_time_ns,
                        )?;
                    } else {
                        exporter.public_provenance(
                            &serde_json::to_vec(&input.payload).map_err(|e| e.to_string())?,
                            input.receive_ns,
                            Some(input.connection),
                            input.wall_time_ns,
                        )?;
                    }
                }
                "exchange_rules" | "server_time" => {
                    let body = input
                        .raw
                        .as_deref()
                        .ok_or("official record missing raw evidence")?
                        .as_bytes();
                    let (endpoint, offset) = if input.kind == "exchange_rules" {
                        ("/fapi/v1/exchangeInfo", None)
                    } else {
                        let sent = input.payload["sent_ms"]
                            .as_u64()
                            .ok_or("missing clock send time")?;
                        let received = input.payload["received_ms"]
                            .as_u64()
                            .ok_or("missing clock receive time")?;
                        (
                            "/fapi/v1/time",
                            Some(crate::rest::binance_clock_offset(sent, received, body)?),
                        )
                    };
                    exporter.clock(input.receive_ns)?;
                    if let Err(reason) = exporter.session.official_at_with_validity(
                        &mut exporter.engine,
                        endpoint,
                        body,
                        input.receive_ns,
                        input.wall_time_ns,
                        offset,
                        input.validate_authority()?.valid_until_ns,
                    ) {
                        count(&mut exporter.refused, &reason);
                    }
                }
                "official_unavailable" => {
                    exporter.clock(input.receive_ns)?;
                    exporter
                        .engine
                        .apply(mm_core::engine::Event::AuthorityUnavailable {
                            endpoint: match input.payload["source"].as_str() {
                                Some("exchange_rules") => "/fapi/v1/exchangeInfo",
                                _ => "/fapi/v1/time",
                            }
                            .into(),
                            reason: input.payload["reason"]
                                .as_str()
                                .unwrap_or("official source unavailable")
                                .into(),
                            now_ns: input.receive_ns.max(exporter.engine.state().clock_ns),
                        })?;
                }
                "public_heartbeat" => exporter.heartbeat(input.receive_ns)?,
                "disconnect" => exporter.disconnect()?,
                "canonical" => exporter.canonical(
                    serde_json::from_value(input.payload.clone())
                        .map_err(|_| "invalid canonical stream frame")?,
                )?,
                kind if kind.starts_with("private") => {
                    return Err(
                        "evidence WAL holds private records: their flows need the core WAL's decisions; export covers public runs only"
                            .into(),
                    );
                }
                _ => return Err("unknown stream record kind".into()),
            }
        }
        if reader.torn().is_some() {
            if index != last {
                return Err(format!(
                    "{}: incomplete frame inside a sealed segment",
                    path.display()
                ));
            }
            count(&mut exporter.breaks, "torn_final_record_ignored");
        }
    }
    Ok(inputs)
}
