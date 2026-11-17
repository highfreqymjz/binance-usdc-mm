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
        observed_training::{
            CoverageEvidence, InitialSnapshot, ReceiptEvidence, Received, Sequence, SourceEncoding,
            SourceStamp,
        },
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
    /// Actual model-prior time; never shifted to the first successful receipt.
    pub prior_time: f64,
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
        if !self.prior_time.is_finite()
            || self.prior_time < 0.0
            || self.observation.len() != self.features.len()
            || self.initial_flow.is_empty()
            || self.maximum_market_age_ns == 0
        {
            return Err(
                "export spec needs one observation rule per feature, a flow and a market age bound"
                    .into(),
            );
        }
        self.schema.validate()?;
        mm_core::joint::belief_qvi::model_instant_ns(self.time_origin_ns, self.prior_time)?;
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
    /// Every tapped packet, including gaps and packets excluded from scoring.
    pub receipt_audit: Vec<ReceiptEvidence>,
    /// Original UTF-8 payloads keyed by SHA-256, stored once per unique input.
    pub wire_payloads: BTreeMap<String, String>,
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
pub const FORMAT: &str = "mm-training-dataset-v3";
pub const MAXIMUM_WIRE_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
pub const MAXIMUM_DATASET_WIRE_BYTES: usize = 256 * 1024 * 1024;

fn validate_wire_payload(
    public: &mm_core::input::PublicObservation,
    hash: &str,
    raw: &[u8],
) -> Result<()> {
    if crate::hash(raw) != hash || public.raw_sha256 != hash {
        return Err("training source raw payload hash mismatch".into());
    }
    let wrapper: serde_json::Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let payload = wrapper.get("data").unwrap_or(&wrapper);
    if crate::hash(&serde_json::to_vec(payload).map_err(|e| e.to_string())?)
        != public.payload_sha256
    {
        return Err("training normalized exchange payload hash mismatch".into());
    }
    Ok(())
}

/// Only a fact carried by this packet can create a new feature measurement.
/// Own-order/risk/memory coordinates need their explicit model/reset contract;
/// their presence in canonical state is not an independent observation here.
fn packet_observes(feature: &Feature, frame: &mm_core::input::Frame) -> bool {
    use mm_core::input::Fact;
    let mark = frame
        .facts
        .iter()
        .any(|f| matches!(f, Fact::OfficialMark(_)));
    let depth = frame
        .facts
        .iter()
        .any(|f| matches!(f, Fact::BookSnapshot(_) | Fact::BookDelta(_)));
    match feature {
        Feature::MarkPrice | Feature::MarkReceiptAge => mark,
        Feature::Reference => frame
            .facts
            .iter()
            .any(|f| matches!(f, Fact::ReferencePrice(_))),
        Feature::BestBid
        | Feature::BestAsk
        | Feature::DepthImbalance { .. }
        | Feature::MarketAge => depth,
        // This derived edge also uses an existing order/book anchor. It is
        // only a receipt-derived coordinate when a new official mark arrived,
        // consistent with the legacy no-common-Mark feature binding.
        Feature::QuoteEdge { .. } => mark,
        _ => false,
    }
}

fn feature_sources(
    feature: &Feature,
    state: &mm_core::engine::State,
    audit: &[ReceiptEvidence],
    current: &ReceiptEvidence,
) -> Vec<SourceStamp> {
    let source = match feature {
        Feature::MarkPrice | Feature::MarkReceiptAge => state
            .official_mark
            .as_ref()
            .map(|value| ("public/markPrice", value.receive_ns)),
        Feature::Reference => state
            .reference_price
            .as_ref()
            .map(|value| ("public/markPrice", value.receive_ns)),
        Feature::BestBid
        | Feature::BestAsk
        | Feature::DepthImbalance { .. }
        | Feature::MarketAge => Some(("public/depth", state.book.receive_ns)),
        _ => None,
    };
    let Some((source, received)) = source else {
        return vec![];
    };
    // Match retained evidence, rather than constructing a fictitious source
    // identity from a feature timestamp. Unknown pre-export context stays so.
    audit
        .iter()
        .chain(std::iter::once(current))
        .rev()
        .find(|receipt| receipt.source == source && receipt.receive_ns == received)
        .map(|receipt| {
            vec![SourceStamp {
                run_id: receipt.run_id.clone(),
                source: receipt.source.clone(),
                epoch: receipt.epoch,
                sequence: receipt.sequence,
                receive_ns: receipt.receive_ns,
                evidence_sha256: receipt.evidence_sha256.clone(),
            }]
        })
        .unwrap_or_default()
}

impl Dataset {
    /// Validate the actual evidence consumed by calibration/building. Previous
    /// formats and implicit masks/units are rejected instead of reconstructed.
    pub fn validate(&self) -> Result<()> {
        if self.format != FORMAT {
            return Err("unknown training dataset format".into());
        }
        self.spec.validate()?;
        if crate::hash(&serde_json::to_vec(&self.spec).map_err(|e| e.to_string())?)
            != self.spec_sha256
        {
            return Err("training spec identity mismatch".into());
        }
        if self.annotations.len() != self.sequences.len() {
            return Err("training annotation/sequence dimensions differ".into());
        }
        let wire_bytes = self
            .wire_payloads
            .values()
            .try_fold(0usize, |sum, payload| {
                if payload.len() > MAXIMUM_WIRE_PAYLOAD_BYTES {
                    return Err("training payload capacity exceeded");
                }
                sum.checked_add(payload.len())
                    .ok_or("training payload capacity overflow")
            })?;
        if wire_bytes > MAXIMUM_DATASET_WIRE_BYTES {
            return Err("training wire evidence capacity exceeded".into());
        }
        for (hash, payload) in &self.wire_payloads {
            if crate::hash(payload.as_bytes()) != *hash {
                return Err("training wire map hash mismatch".into());
            }
        }
        let mut audit = BTreeMap::new();
        let mut source_clocks = BTreeMap::new();
        for receipt in &self.receipt_audit {
            // Audit-only packets can carry no usable feature values. Validate
            // metadata and its explicit mask independently of training values.
            let mask_shape: Vec<_> = receipt
                .feature_received
                .iter()
                .map(|b| b.then_some(0.0))
                .collect();
            receipt.validate(&mask_shape)?;
            if receipt.feature_received.len() != self.spec.features.len() {
                return Err("training audit mask dimension mismatch".into());
            }
            for (feature, received) in self.spec.features.iter().zip(&receipt.feature_received) {
                if !received {
                    continue;
                }
                let allowed = match feature {
                    Feature::MarkPrice | Feature::MarkReceiptAge | Feature::Reference => receipt
                        .public
                        .as_ref()
                        .is_some_and(|p| p.stream == mm_core::input::PublicStream::Mark),
                    Feature::QuoteEdge { .. } => {
                        !self
                            .spec
                            .features
                            .iter()
                            .any(|f| matches!(f, Feature::MarkPrice))
                            && receipt
                                .public
                                .as_ref()
                                .is_some_and(|p| p.stream == mm_core::input::PublicStream::Mark)
                    }
                    Feature::BestBid
                    | Feature::BestAsk
                    | Feature::DepthImbalance { .. }
                    | Feature::MarketAge => receipt.public.as_ref().is_some_and(|p| {
                        matches!(
                            p.stream,
                            mm_core::input::PublicStream::DepthSnapshot
                                | mm_core::input::PublicStream::DepthDelta
                        )
                    }),
                    _ => false,
                };
                if !allowed {
                    return Err("training feature mask contradicts source semantics".into());
                }
            }
            let key = (
                receipt.run_id.clone(),
                receipt.source.clone(),
                receipt.epoch,
                receipt.sequence,
            );
            if audit.insert(key, receipt).is_some() {
                return Err("duplicate training receipt identity".into());
            }
            let source_key = (&receipt.run_id, &receipt.source);
            if let Some((epoch, sequence, time)) = source_clocks.insert(
                source_key,
                (receipt.epoch, receipt.sequence, receipt.receive_ns),
            ) {
                if receipt.epoch < epoch
                    || receipt.epoch == epoch && receipt.sequence <= sequence
                    || receipt.receive_ns < time
                {
                    return Err("training source receipt watermark moved backwards".into());
                }
            }
            if let SourceEncoding::RawJson { sha256 } = &receipt.encoding {
                let payload = self
                    .wire_payloads
                    .get(sha256)
                    .ok_or("training original source bytes missing")?;
                if let Some(public) = &receipt.public {
                    validate_wire_payload(public, sha256, payload.as_bytes())?;
                }
            }
            if let Some(public) = &receipt.public {
                let exchange = public
                    .transaction_ms
                    .or(public.event_ms)
                    .map(|ms| {
                        ms.checked_mul(1_000_000)
                            .ok_or("training exchange timestamp overflow")
                    })
                    .transpose()?;
                if exchange != receipt.exchange_time_ns {
                    return Err("training exchange clock semantics mismatch".into());
                }
            }
        }
        for (sequence, notes) in self.sequences.iter().zip(&self.annotations) {
            sequence.validate_feature_dimension(self.spec.features.len())?;
            if notes.len() != sequence.received.len() || sequence.prior_time != self.spec.prior_time
            {
                return Err(
                    "training sequence initialization or annotation contract mismatch".into(),
                );
            }
            for receipt in std::iter::once(&sequence.initial_receipt)
                .chain(sequence.received.iter().map(|r| &r.receipt))
            {
                let key = (
                    receipt.run_id.clone(),
                    receipt.source.clone(),
                    receipt.epoch,
                    receipt.sequence,
                );
                let saved = audit
                    .get(&key)
                    .ok_or("training sequence receipt absent from audit")?;
                if serde_json::to_value(receipt).map_err(|e| e.to_string())?
                    != serde_json::to_value(saved).map_err(|e| e.to_string())?
                {
                    return Err("training sequence/audit evidence mismatch".into());
                }
                if receipt.causal_gap.is_some() || receipt.training_exclusion.is_some() {
                    return Err("training sequence crosses unidentified coverage gap".into());
                }
            }
            let start_ns = mm_core::joint::belief_qvi::model_instant_ns(
                self.spec.time_origin_ns,
                sequence.start,
            )?;
            if start_ns != sequence.initial_receipt.receive_ns
                || start_ns != sequence.initial_snapshot.sampled_ns
            {
                return Err("training initial receipt clock mismatch".into());
            }
            for (feature, sources) in self
                .spec
                .features
                .iter()
                .zip(&sequence.initial_snapshot.sources)
            {
                for source in sources {
                    let expected = match feature {
                        Feature::Reference | Feature::MarkPrice | Feature::MarkReceiptAge => {
                            Some("public/markPrice")
                        }
                        Feature::BestBid
                        | Feature::BestAsk
                        | Feature::DepthImbalance { .. }
                        | Feature::MarketAge => Some("public/depth"),
                        _ => None,
                    };
                    if expected != Some(source.source.as_str()) {
                        return Err("training initial feature/source semantics mismatch".into());
                    }
                    let key = (
                        source.run_id.clone(),
                        source.source.clone(),
                        source.epoch,
                        source.sequence,
                    );
                    let receipt = audit
                        .get(&key)
                        .ok_or("training context source absent from audit")?;
                    if receipt.receive_ns != source.receive_ns
                        || receipt.evidence_sha256 != source.evidence_sha256
                        || source.receive_ns > start_ns
                    {
                        return Err("training context source identity/time mismatch".into());
                    }
                }
            }
            let mut previous = start_ns;
            let mut epochs = BTreeMap::new();
            epochs.insert(
                (
                    &sequence.initial_receipt.run_id,
                    &sequence.initial_receipt.source,
                ),
                sequence.initial_receipt.epoch,
            );
            for record in &sequence.received {
                let key = (&record.receipt.run_id, &record.receipt.source);
                if record.receipt.receive_ns < previous
                    || epochs
                        .insert(key, record.receipt.epoch)
                        .is_some_and(|epoch| epoch != record.receipt.epoch)
                {
                    return Err("training sequence crosses backward clock or source epoch".into());
                }
                previous = record.receipt.receive_ns;
                if mm_core::joint::belief_qvi::model_instant_ns(
                    self.spec.time_origin_ns,
                    record.end,
                )? != record.receipt.receive_ns
                {
                    return Err("training receipt clock mismatch".into());
                }
            }
        }
        Ok(())
    }
}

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
    receipt_audit: Vec<ReceiptEvidence>,
    wire_payloads: BTreeMap<String, String>,
    wire_bytes: usize,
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
            receipt_audit: vec![],
            wire_payloads: BTreeMap::new(),
            wire_bytes: 0,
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
    /// An official (rules/time/unavailable) record. Its response is read on
    /// the request path and journaled after stream frames received later, so
    /// its receive time may precede the replay clock; the live Session
    /// applies it at `max(receive_ns, kernel clock)` in WAL order
    /// (`Session::official_at_with_validity`), and so does the export.
    fn official_clock(&mut self, receive_ns: u64) {
        self.last_receive_ns = self.last_receive_ns.max(receive_ns);
        self.replayed += 1;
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
        self.observe(receive_ns, Some(raw))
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
        self.observe(receive_ns, None)
    }
    /// One canonical frame (a synthetic or canonical source).
    pub fn canonical(&mut self, frame: mm_core::input::Frame) -> Result<()> {
        let receive_ns = frame.receive_ns;
        self.clock(receive_ns)?;
        if let Err(reason) = self.session.canonical(&mut self.engine, frame, receive_ns) {
            count(&mut self.refused, &reason);
        }
        self.observe(receive_ns, None)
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
    fn receipt_evidence(
        &mut self,
        batch: &crate::session::TappedBatch,
        raw: Option<&[u8]>,
    ) -> Result<ReceiptEvidence> {
        let frame = &batch.frame;
        let public = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) => Some(value.clone()),
            _ => None,
        });
        let encoding = if let Some(raw) = raw.filter(|raw| crate::hash(raw) == frame.evidence_hash)
        {
            if raw.len() > MAXIMUM_WIRE_PAYLOAD_BYTES {
                return Err("training wire payload exceeds retained evidence capacity".into());
            }
            let sha256 = crate::hash(raw);
            if let Some(public) = &public {
                validate_wire_payload(public, &sha256, raw)?;
            }
            if !self.wire_payloads.contains_key(&sha256) {
                self.wire_bytes = self
                    .wire_bytes
                    .checked_add(raw.len())
                    .ok_or("training wire capacity overflow")?;
                if self.wire_bytes > MAXIMUM_DATASET_WIRE_BYTES {
                    return Err("training dataset wire evidence capacity exceeded".into());
                }
                self.wire_payloads.insert(
                    sha256.clone(),
                    std::str::from_utf8(raw)
                        .map_err(|_| "training source payload is not UTF-8")?
                        .to_owned(),
                );
            }
            SourceEncoding::RawJson { sha256 }
        } else {
            SourceEncoding::CanonicalOnly {
                reason: "original source bytes are unavailable at canonical ingress".into(),
            }
        };
        let state = self.engine.state();
        let units = state.config.contract.units();
        Ok(ReceiptEvidence {
            run_id: frame.run_id.clone(),
            source: frame.source.clone(),
            epoch: frame.epoch,
            sequence: frame.sequence,
            receive_ns: frame.receive_ns,
            applied_ns: batch.apply_ns,
            wall_time_ns: frame.wall_time_ns,
            exchange_time_ns: frame.exchange_time_ns,
            evidence_sha256: frame.evidence_hash.clone(),
            public,
            public_coverage: state
                .public_sources
                .iter()
                .map(|(source, c)| {
                    (
                        source.clone(),
                        CoverageEvidence {
                            epoch: c.epoch,
                            history_incomplete: c.history_incomplete,
                            last_receive_ns: c.last_receive_ns,
                            gap: c.gap.clone(),
                            native_sequence: c.native_sequence,
                            reconstruction_until: c.reconstruction_until,
                            reconstruction_started_ns: c.reconstruction_started_ns,
                            missing_native_sequences: c.missing_native_sequences.clone(),
                        },
                    )
                })
                .collect(),
            causal_gap: batch.causal_gap.clone(),
            training_exclusion: batch.training_exclusion.clone(),
            feature_received: vec![false; self.spec.features.len()],
            canonical_price_decimals: units.price_decimals,
            canonical_quantity_decimals: units.quantity_decimals,
            canonical_money_decimals: state.config.contract.money_decimals,
            encoding,
            clock_offset_ms: None,
        })
    }
    fn observe(&mut self, now_ns: u64, raw: Option<&[u8]>) -> Result<()> {
        for batch in self.session.take_tapped() {
            let mut receipt = self.receipt_evidence(&batch, raw)?;
            if let Err(reason) = self.accept(&batch, now_ns, &mut receipt) {
                self.end(&reason);
            }
            self.receipt_audit.push(receipt);
        }
        Ok(())
    }
    /// The session's model-ingestion gates, in its order.
    fn accept(
        &mut self,
        batch: &crate::session::TappedBatch,
        now_ns: u64,
        receipt: &mut ReceiptEvidence,
    ) -> Result<()> {
        if let Some(reason) = &batch.training_exclusion {
            return Err(format!("training receipt excluded: {reason}"));
        }
        if let Some(reason) = &batch.causal_gap {
            return Err(format!("causal history gap: {reason}"));
        }
        if self
            .receipt_audit
            .iter()
            .rev()
            .find(|previous| previous.run_id == receipt.run_id && previous.source == receipt.source)
            .is_some_and(|previous| previous.epoch != receipt.epoch)
        {
            self.end("source_epoch_changed");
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
        let canonical_values = observed_values(&self.spec.features, state, &received)?;
        let initial_snapshot = InitialSnapshot {
            sampled_ns: batch.frame.receive_ns,
            canonical_values: canonical_values.clone(),
            sources: self
                .spec
                .features
                .iter()
                .map(|feature| feature_sources(feature, state, &self.receipt_audit, receipt))
                .collect(),
        };
        let mut features = canonical_values;
        for (index, (feature, value)) in self.spec.features.iter().zip(&mut features).enumerate() {
            if !packet_observes(feature, &batch.frame)
                || matches!(feature, Feature::QuoteEdge { .. })
                    && self
                        .spec
                        .features
                        .iter()
                        .any(|f| matches!(f, Feature::MarkPrice))
            {
                *value = None;
            }
            receipt.feature_received[index] = value.is_some();
        }
        receipt.validate(&features)?;
        let note = Annotation {
            signature: batch.signature.clone(),
            content: batch.content.clone(),
            mark_ticks: if packet_observes(&Feature::MarkPrice, &batch.frame) {
                state
                    .official_mark
                    .as_ref()
                    .map(|m| m.price_atoms as f64 / state.config.contract.units().tick as f64)
            } else {
                None
            },
        };
        let Some((sequence, notes)) = &mut self.current else {
            self.current = Some((
                Sequence {
                    prior_time: self.spec.prior_time,
                    initial_snapshot,
                    initial_receipt: receipt.clone(),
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
            receipt: receipt.clone(),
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
        let dataset = Dataset {
            format: FORMAT.into(),
            receipt_audit: self.receipt_audit,
            wire_payloads: self.wire_payloads,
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
        };
        dataset.validate()?;
        Ok(dataset)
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
                    exporter.official_clock(input.receive_ns);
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
                    // Its receipt is built now, against the coverage the
                    // kernel had when it applied it, not after later frames.
                    let applied = exporter.engine.state().clock_ns;
                    let before = exporter.receipt_audit.len();
                    exporter.observe(applied, None)?;
                    // The clock query's receipt carries its offset bounds:
                    // the evidence that turns receive − exchange time into
                    // a delivery delay (#96).
                    if let Some(offset) = offset {
                        for receipt in &mut exporter.receipt_audit[before..] {
                            if receipt.source == "official/fapi/v1/time" {
                                receipt.clock_offset_ms = Some(offset);
                            }
                        }
                    }
                }
                "official_unavailable" => {
                    exporter.official_clock(input.receive_ns);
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

#[cfg(test)]
mod source_evidence_checks {
    use super::*;
    use mm_core::input::{PublicObservation, PublicStream};

    fn dataset() -> Dataset {
        // Fixed real protocol shape: original decimal spelling and the mark
        // message's T (funding schedule) are retained without inventing a
        // transaction timestamp. This fixture tests evidence, not a market fit.
        let payload = r#"{"e":"markPriceUpdate","E":1000,"s":"BTCUSDC","p":"100.000100","i":"100.000000","r":"0.00010000","T":28800000}"#;
        let raw_hash = crate::hash(payload.as_bytes());
        let normalized: serde_json::Value = serde_json::from_str(payload).unwrap();
        let public = PublicObservation {
            stream: PublicStream::Mark,
            epoch: 1,
            connection: Some(7),
            environment: Some("live".into()),
            historical: false,
            event_id: "1000".into(),
            native_sequence: None,
            native_parent: None,
            first_sequence: None,
            event_ms: Some(1000),
            transaction_ms: None,
            payload_sha256: crate::hash(&serde_json::to_vec(&normalized).unwrap()),
            raw_sha256: raw_hash.clone(),
        };
        let receipt = ReceiptEvidence {
            run_id: "source-check".into(),
            source: "public/markPrice".into(),
            epoch: 1,
            sequence: 1,
            receive_ns: 1_100_000_000,
            applied_ns: 1_100_000_000,
            wall_time_ns: 5_000_000_000,
            exchange_time_ns: Some(1_000_000_000),
            evidence_sha256: raw_hash.clone(),
            public: Some(public),
            public_coverage: BTreeMap::new(),
            causal_gap: None,
            training_exclusion: None,
            feature_received: vec![true, false],
            canonical_price_decimals: 4,
            canonical_quantity_decimals: 3,
            canonical_money_decimals: 6,
            encoding: SourceEncoding::RawJson {
                sha256: raw_hash.clone(),
            },
            clock_offset_ms: None,
        };
        let spec: Spec = serde_json::from_value(serde_json::json!({
            "time_origin_ns":0, "prior_time":1.1,
            "features":["MarkPrice","BestBid"], "observation":["Conditioned","Conditioned"],
            "initial":{"mode":0,"coordinates":[100.0001,99.0]}, "initial_flow":"declared",
            "support":SupportDomain::default(), "maximum_market_age_ns":1_000_000_000_u64,
            "schema":{"version":"source-evidence-check"}
        }))
        .unwrap();
        Dataset {
            format: FORMAT.into(),
            receipt_audit: vec![receipt.clone()],
            wire_payloads: BTreeMap::from([(raw_hash, payload.into())]),
            source_kind: "fixed-protocol-invariant".into(),
            symbol: "BTCUSDC".into(),
            inputs: vec![],
            spec_sha256: crate::hash(&serde_json::to_vec(&spec).unwrap()),
            spec,
            sequences: vec![Sequence {
                prior_time: 1.1,
                initial: InformationState {
                    mode: 0,
                    coordinates: vec![100.0001, 99.0],
                },
                start: 1.1,
                initial_receipt: receipt.clone(),
                initial_snapshot: InitialSnapshot {
                    sampled_ns: receipt.receive_ns,
                    canonical_values: vec![Some(100.0001), Some(99.0)],
                    sources: vec![
                        vec![SourceStamp {
                            run_id: receipt.run_id.clone(),
                            source: receipt.source.clone(),
                            epoch: 1,
                            sequence: 1,
                            receive_ns: receipt.receive_ns,
                            evidence_sha256: receipt.evidence_sha256.clone(),
                        }],
                        vec![],
                    ],
                },
                initial_features: vec![Some(100.0001), None],
                observation: vec![FeatureObservation::Conditioned; 2],
                received: vec![],
            }],
            annotations: vec![vec![]],
            signatures: BTreeMap::new(),
            breaks: BTreeMap::new(),
            replayed: 1,
            refused: BTreeMap::new(),
            caveats: vec![],
        }
    }

    #[test]
    fn source_evidence_preserves_wire_precision_and_rejects_stale_features() {
        let data = dataset();
        data.validate().unwrap();
        assert!(
            data.wire_payloads
                .values()
                .next()
                .unwrap()
                .contains("100.000100")
        );
        assert_eq!(
            data.receipt_audit[0]
                .public
                .as_ref()
                .unwrap()
                .transaction_ms,
            None
        );
        let mut stale = data.clone();
        stale.sequences[0].initial_features[1] = Some(99.0);
        assert!(stale.validate().unwrap_err().contains("feature mask"));
        let mut source = data.clone();
        source.sequences[0].initial_snapshot.sources[0][0].source = "public/aggTrade".into();
        assert!(source.validate().unwrap_err().contains("feature/source"));
        let mut wire = data.clone();
        wire.wire_payloads.values_mut().next().unwrap().push(' ');
        assert!(wire.validate().unwrap_err().contains("wire map hash"));
        let mut spec = data.clone();
        spec.spec.prior_time = 1.2;
        assert!(spec.validate().unwrap_err().contains("spec identity"));
        let mut old = data.clone();
        old.format = "mm-training-dataset-v2".into();
        assert_eq!(
            old.validate().unwrap_err(),
            "unknown training dataset format"
        );
        let mut missing = serde_json::to_value(data).unwrap();
        missing.as_object_mut().unwrap().remove("receipt_audit");
        assert!(serde_json::from_value::<Dataset>(missing).is_err());
    }
}
