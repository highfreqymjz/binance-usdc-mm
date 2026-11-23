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
use std::{collections::BTreeMap, sync::Arc};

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
    pub receipt_audit: Vec<Arc<ReceiptEvidence>>,
    /// Original UTF-8 payloads keyed by SHA-256, shared with fit snapshots.
    pub wire_payloads: BTreeMap<String, Arc<str>>,
    pub source_kind: String,
    pub symbol: String,
    pub inputs: Vec<Input>,
    pub spec_sha256: String,
    pub spec: Spec,
    pub sequences: Vec<Sequence>,
    /// Parallel to each sequence's `received`.
    pub annotations: Vec<Arc<Vec<Annotation>>>,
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
/// The push error of an [`Assembler`] whose retained wire bytes are full.
pub const WIRE_CAPACITY_EXCEEDED: &str = "training dataset wire evidence capacity exceeded";

/// Bind public metadata to bytes whose raw digest was already checked.
fn validate_canonical_payload(
    public: &mm_core::input::PublicObservation,
    hash: &str,
    raw: &[u8],
) -> Result<()> {
    if public.raw_sha256 != hash {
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
#[derive(Default)]
struct PacketFacts {
    mark: bool,
    reference: bool,
    depth: bool,
}

impl PacketFacts {
    fn from_frame(frame: &mm_core::input::Frame) -> Self {
        use mm_core::input::Fact;
        let mut facts = Self::default();
        for fact in &frame.facts {
            match fact {
                Fact::OfficialMark(_) => facts.mark = true,
                Fact::ReferencePrice(_) => facts.reference = true,
                Fact::BookSnapshot(_) | Fact::BookDelta(_) => facts.depth = true,
                _ => (),
            }
        }
        facts
    }

    fn observes(&self, feature: &Feature) -> bool {
        match feature {
            Feature::MarkPrice | Feature::MarkReceiptAge => self.mark,
            Feature::Reference => self.reference,
            Feature::BestBid
                | Feature::BestAsk
                | Feature::DepthImbalance { .. }
                | Feature::MarketAge => self.depth,
            // This derived edge also uses an existing order/book anchor. It is
            // only a receipt-derived coordinate when a new official mark arrived,
            // consistent with the no-common-Mark feature binding.
            Feature::QuoteEdge { .. } => self.mark,
            _ => false,
        }
    }
}

fn feature_sources(
    feature: &Feature,
    state: &mm_core::engine::State,
    audit: &[Arc<ReceiptEvidence>],
    newest_by_source: &BTreeMap<String, Arc<ReceiptEvidence>>,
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
    // The value in force is almost always the source's newest packet: the
    // current one, else the newest retained one. Only when that packet was
    // received but did not set the value is the audit searched backwards.
    let matches =
        |receipt: &&ReceiptEvidence| receipt.source == source && receipt.receive_ns == received;
    Some(current)
        .filter(matches)
        .or_else(|| newest_by_source.get(source).map(Arc::as_ref).filter(matches))
        .or_else(|| audit.iter().map(Arc::as_ref).rev().find(matches))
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
                receipt.run_id.as_str(),
                receipt.source.as_str(),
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
                    validate_canonical_payload(public, sha256, payload.as_bytes())?;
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
                    receipt.run_id.as_str(),
                    receipt.source.as_str(),
                    receipt.epoch,
                    receipt.sequence,
                );
                let saved = audit
                    .get(&key)
                    .ok_or("training sequence receipt absent from audit")?;
                if !Arc::ptr_eq(receipt, saved) && receipt.as_ref() != saved.as_ref() {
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
                        source.run_id.as_str(),
                        source.source.as_str(),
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
            for record in sequence.received.iter() {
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

/// Turns committed batches and the Core state each one left into the
/// dataset's sequences, receipts and retained wire payloads. It holds no
/// kernel: [`Exporter`] feeds it from a replay, the model lifecycle
/// (`model_lifecycle`) from the live session's own committed batches.
#[derive(Serialize, Deserialize)]
pub struct Assembler {
    spec: Spec,
    current: Option<(Sequence, Vec<Annotation>)>,
    last_time: Option<f64>,
    sequences: Vec<Sequence>,
    annotations: Vec<Arc<Vec<Annotation>>>,
    signatures: BTreeMap<String, u64>,
    breaks: BTreeMap<String, u64>,
    receipt_audit: Vec<Arc<ReceiptEvidence>>,
    /// The newest receipt of each source, and the epoch of the newest
    /// receipt of each (run, source): what `accept` and `feature_sources`
    /// used to find by scanning the audit backwards for every packet.
    newest_by_source: BTreeMap<String, Arc<ReceiptEvidence>>,
    epoch_by_run_source: BTreeMap<String, BTreeMap<String, u64>>,
    wire_payloads: BTreeMap<String, Arc<str>>,
    wire_bytes: usize,
    maximum_wire_bytes: usize,
    records: u64,
    /// Accepted records that carry an exchange-timed aggressor trade, by
    /// side (0 buy, 1 sell): the events the physical-time Hawkes fit reads.
    aggressor_events: [u64; 2],
    /// `take_public` already took an earlier part of the oldest sequence
    /// still held.
    #[serde(default)]
    continued: bool,
}

/// What the physical-time public fits read of one accepted record: its end
/// on the model clock (receive time, s), its exchange event time, the
/// aggressor trades it carries (lots; buy, sell) and the depth imbalance if
/// this record observed it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PublicEvent {
    pub end: f64,
    pub exchange_time_ns: Option<u64>,
    pub trades: [Option<i64>; 2],
    pub imbalance: Option<f64>,
}
impl PublicEvent {
    pub fn of(record: &Received, note: &Annotation, imbalance_axis: usize) -> Self {
        Self {
            end: record.end,
            exchange_time_ns: record.receipt.exchange_time_ns,
            trades: note.content.as_ref().map_or([None, None], |content| {
                [
                    content.trades[0].as_ref().map(|trade| trade.lots),
                    content.trades[1].as_ref().map(|trade| trade.lots),
                ]
            }),
            imbalance: record.features.get(imbalance_axis).copied().flatten(),
        }
    }
    /// Whether the physical-time fit reads an aggressor trade on each side.
    pub fn aggressors(&self) -> [bool; 2] {
        let timed = self.exchange_time_ns.is_some();
        [timed && self.trades[0].is_some(), timed && self.trades[1].is_some()]
    }
}
/// One uninterrupted observed sequence as the public fits read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicRun {
    pub start: f64,
    pub events: Vec<PublicEvent>,
}
/// Accepted records leaving an assembler (`Assembler::take_public`).
/// `continues`: they extend the sequence the previous piece ended in.
#[derive(Debug, Clone, PartialEq)]
pub struct PublicPiece {
    pub start: f64,
    pub continues: bool,
    pub events: Vec<PublicEvent>,
}

/// `Assembler::last_accepted`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AcceptedRecord {
    pub exchange_time: Option<f64>,
    pub trades: [Option<i64>; 2],
    pub imbalance: Option<f64>,
    pub ordinal: u64,
}

pub struct Exporter {
    _dir: tempfile_dir::Dir,
    engine: Engine,
    session: Session,
    assembler: Assembler,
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

impl Assembler {
    pub fn new(spec: Spec) -> Result<Self> {
        Self::with_capacity(spec, MAXIMUM_DATASET_WIRE_BYTES)
    }
    /// `maximum_wire_bytes` bounds the retained original payloads; reaching
    /// it is an error of the push, never a silent truncation.
    pub fn with_capacity(spec: Spec, maximum_wire_bytes: usize) -> Result<Self> {
        spec.validate()?;
        if maximum_wire_bytes == 0 || maximum_wire_bytes > MAXIMUM_DATASET_WIRE_BYTES {
            return Err("training wire capacity outside the dataset bound".into());
        }
        Ok(Self {
            spec,
            current: None,
            last_time: None,
            sequences: vec![],
            annotations: vec![],
            signatures: BTreeMap::new(),
            breaks: BTreeMap::new(),
            receipt_audit: vec![],
            newest_by_source: BTreeMap::new(),
            epoch_by_run_source: BTreeMap::new(),
            wire_payloads: BTreeMap::new(),
            wire_bytes: 0,
            maximum_wire_bytes,
            records: 0,
            aggressor_events: [0; 2],
            continued: false,
        })
    }
    /// Hands over every accepted record as the public fits read it and
    /// stops holding them: the records, annotations, receipts and payloads
    /// are dropped, while what the gates read of the past (the open
    /// sequence, the last time, each source's newest receipt and epoch)
    /// stays. A consumer that calls this after every push holds a stream,
    /// not a dataset; the audit of what was taken is the journal it came
    /// from.
    pub fn take_public(&mut self, imbalance_axis: usize) -> Vec<PublicPiece> {
        let piece = |sequence: &Sequence, notes: &[Annotation]| PublicPiece {
            start: sequence.start,
            continues: false,
            events: sequence
                .received
                .iter()
                .zip(notes)
                .map(|(record, note)| PublicEvent::of(record, note, imbalance_axis))
                .collect(),
        };
        let mut pieces: Vec<PublicPiece> = self
            .sequences
            .drain(..)
            .zip(self.annotations.drain(..))
            .map(|(sequence, notes)| piece(&sequence, &notes))
            .collect();
        if let Some((sequence, notes)) = &mut self.current {
            pieces.push(piece(sequence, notes));
            Arc::make_mut(&mut sequence.received).clear();
            notes.clear();
        }
        if let Some(first) = pieces.first_mut() {
            first.continues = self.continued;
        }
        self.continued = self.current.is_some();
        self.receipt_audit.clear();
        self.wire_payloads.clear();
        self.wire_bytes = 0;
        pieces
    }
    pub fn spec(&self) -> &Spec {
        &self.spec
    }
    /// Records accepted into sequences (priors excluded).
    pub fn records(&self) -> u64 {
        self.records
    }
    pub fn receipt_count(&self) -> usize {
        self.receipt_audit.len()
    }
    pub fn wire_bytes(&self) -> usize {
        self.wire_bytes
    }
    /// Accepted records with an exchange-timed aggressor trade, buy and sell.
    pub fn aggressor_events(&self) -> [u64; 2] {
        self.aggressor_events
    }
    /// The record the last successful push appended to the open sequence,
    /// as the physical-time fits read it: its exchange event time (model
    /// clock), the aggressor trades it carries (lots; buy, sell) and the
    /// depth imbalance if this record observed it. `ordinal` changes when a
    /// new sequence has started since.
    pub fn last_accepted(&self) -> Option<AcceptedRecord> {
        let (sequence, notes) = self.current.as_ref()?;
        let (record, note) = sequence.received.last().zip(notes.last())?;
        let imbalance = self
            .spec
            .features
            .iter()
            .position(|feature| matches!(feature, Feature::DepthImbalance { .. }))
            .and_then(|index| record.features.get(index).copied().flatten());
        let trades = note.content.as_ref().map_or([None, None], |content| {
            [
                content.trades[0].as_ref().map(|trade| trade.lots),
                content.trades[1].as_ref().map(|trade| trade.lots),
            ]
        });
        Some(AcceptedRecord {
            exchange_time: record
                .receipt
                .exchange_time_ns
                .and_then(|at| {
                    mm_core::joint::belief_qvi::model_time(self.spec.time_origin_ns, at).ok()
                }),
            trades,
            imbalance,
            ordinal: self.sequences.len() as u64,
        })
    }
    /// Sequence breaks and notes so far, by reason.
    pub fn breaks(&self) -> &BTreeMap<String, u64> {
        &self.breaks
    }
    /// Model time of the last accepted record or prior.
    pub fn last_time(&self) -> Option<f64> {
        self.last_time
    }
    pub fn note(&mut self, reason: &str) {
        count(&mut self.breaks, reason);
    }
    pub fn end(&mut self, reason: &str) {
        count(&mut self.breaks, reason);
        if let Some((sequence, notes)) = self.current.take() {
            if sequence.received.is_empty() {
                // A sequence whose records were all taken is not one without
                // records.
                if !(self.continued && self.sequences.is_empty()) {
                    count(&mut self.breaks, "sequence_without_records_dropped");
                }
                if self.sequences.is_empty() {
                    self.continued = false;
                }
            } else {
                self.sequences.push(sequence);
                self.annotations.push(Arc::new(notes));
            }
        }
        self.last_time = None;
    }
    fn receipt_evidence(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::TappedBatch,
        raw: Option<&[u8]>,
    ) -> Result<ReceiptEvidence> {
        let frame = &batch.frame;
        let public = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) => Some(value.clone()),
            _ => None,
        });
        // The raw bytes are hashed once: the same digest selects them,
        // names them and is checked against the packet's own identity.
        let hashed = raw.map(|raw| (raw, crate::hash(raw)));
        let encoding = if let Some((raw, sha256)) =
            hashed.filter(|(_, sha256)| *sha256 == frame.evidence_hash)
        {
            if raw.len() > MAXIMUM_WIRE_PAYLOAD_BYTES {
                return Err("training wire payload exceeds retained evidence capacity".into());
            }
            if let Some(public) = &public {
                validate_canonical_payload(public, &sha256, raw)?;
            }
            if !self.wire_payloads.contains_key(&sha256) {
                let bytes = self
                    .wire_bytes
                    .checked_add(raw.len())
                    .ok_or("training wire capacity overflow")?;
                if bytes > self.maximum_wire_bytes {
                    return Err(WIRE_CAPACITY_EXCEEDED.into());
                }
                self.wire_bytes = bytes;
                self.wire_payloads.insert(
                    sha256.clone(),
                    Arc::from(
                        std::str::from_utf8(raw)
                            .map_err(|_| "training source payload is not UTF-8")?,
                    ),
                );
            }
            SourceEncoding::RawJson { sha256 }
        } else {
            SourceEncoding::CanonicalOnly {
                reason: "original source bytes are unavailable at canonical ingress".into(),
            }
        };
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
                .collect::<BTreeMap<_, _>>()
                .into(),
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
    /// One committed batch with the Core state it left. A batch the gates
    /// refuse ends the sequence; its receipt is retained either way. An
    /// error is a capacity or evidence-identity failure of the dataset itself.
    pub fn push(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::TappedBatch,
        now_ns: u64,
        raw: Option<&[u8]>,
    ) -> Result<()> {
        let mut owned = Some(self.receipt_evidence(state, batch, raw)?);
        let mut shared = None;
        if let Err(reason) = self.accept(state, batch, now_ns, &mut owned, &mut shared) {
            self.end(&reason);
        }
        // A record took the receipt as a shared allocation; a refused batch
        // left it owned. Either way the audit holds the same one.
        let receipt = match (shared, owned) {
            (Some(shared), _) => shared,
            (None, Some(owned)) => Arc::new(owned),
            (None, None) => return Err("training receipt lost during acceptance".into()),
        };
        self.epoch_by_run_source.entry(receipt.run_id.clone()).or_default()
            .insert(receipt.source.clone(), receipt.epoch);
        self.newest_by_source
            .insert(receipt.source.clone(), Arc::clone(&receipt));
        self.receipt_audit.push(receipt);
        Ok(())
    }
    /// The session's model-ingestion gates, in its order.
    fn accept(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::TappedBatch,
        now_ns: u64,
        owned: &mut Option<ReceiptEvidence>,
        shared: &mut Option<Arc<ReceiptEvidence>>,
    ) -> Result<()> {
        let receipt = owned.as_mut().ok_or("training receipt absent")?;
        if let Some(reason) = &batch.training_exclusion {
            return Err(format!("training receipt excluded: {reason}"));
        }
        if let Some(reason) = &batch.causal_gap {
            return Err(format!("causal history gap: {reason}"));
        }
        if self
            .epoch_by_run_source
            .get(&receipt.run_id).and_then(|sources| sources.get(&receipt.source))
            .is_some_and(|previous| *previous != receipt.epoch)
        {
            self.end("source_epoch_changed");
        }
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
        let mut received = delivered(
            state,
            self.spec.time_origin_ns,
            batch.apply_ns,
            &self.spec.support,
            self.spec.maximum_market_age_ns,
        )?;
        // Validate the committed book at application time. The stochastic
        // interval follows the observed packet's receipt time. Exclude a cut
        // containing any later public input rather than backdating its values.
        if state.public_sources.values().any(|cursor| cursor.last_receive_ns > batch.frame.receive_ns) {
            return Err("observation cut contains a later public receipt".into());
        }
        received.time = mm_core::joint::belief_qvi::model_time(self.spec.time_origin_ns, batch.frame.receive_ns)?;
        let canonical_values = observed_values(&self.spec.features, state, &received)?;
        let initial_snapshot = self.current.is_none().then(|| InitialSnapshot {
            sampled_ns: batch.frame.receive_ns,
            canonical_values: canonical_values.clone(),
            sources: self
                .spec
                .features
                .iter()
                .map(|feature| {
                    feature_sources(
                        feature,
                        state,
                        &self.receipt_audit,
                        &self.newest_by_source,
                        receipt,
                    )
                })
                .collect(),
        });
        let mut features = canonical_values;
        let packet = PacketFacts::from_frame(&batch.frame);
        let binds_mark = self.spec.features.iter().any(|f| matches!(f, Feature::MarkPrice));
        for (index, (feature, value)) in self.spec.features.iter().zip(&mut features).enumerate() {
            if !packet.observes(feature) || binds_mark && matches!(feature, Feature::QuoteEdge { .. })
            {
                *value = None;
            }
            receipt.feature_received[index] = value.is_some();
        }
        receipt.validate(&features)?;
        // Nothing changes the receipt from here: the record and the audit
        // share it.
        let receipt = Arc::new(owned.take().ok_or("training receipt absent")?);
        *shared = Some(Arc::clone(&receipt));
        let note = Annotation {
            signature: batch.signature.clone(),
            content: batch.content.clone(),
            mark_ticks: if packet.mark {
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
                    initial_snapshot: initial_snapshot.ok_or("missing sequence start snapshot")?,
                    initial_receipt: Arc::clone(&receipt),
                    initial: self.spec.initial.clone(),
                    start: received.time,
                    received: Arc::new(vec![]),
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
        // The open sequence is the only holder: this appends in place.
        Arc::make_mut(&mut sequence.received).push(Received {
            receipt,
            end: received.time,
            flow: self.spec.initial_flow.clone(),
            label,
            features,
        });
        notes.push(note);
        *self.signatures.entry(batch.signature.clone()).or_default() += 1;
        self.last_time = Some(received.time);
        self.records += 1;
        if batch.frame.exchange_time_ns.is_some()
            && let Some(content) = &batch.content
        {
            for (count, trade) in self.aggressor_events.iter_mut().zip(&content.trades) {
                *count += u64::from(trade.is_some());
            }
        }
        Ok(())
    }
    fn dataset(
        self,
        source_kind: &str,
        symbol: &str,
        inputs: Vec<Input>,
        replayed: u64,
        refused: BTreeMap<String, u64>,
        caveats: Vec<String>,
    ) -> Result<Dataset> {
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
            replayed,
            refused,
            caveats,
        };
        dataset.validate()?;
        Ok(dataset)
    }
    /// Merge sealed generations under the fit prior, then validate one continuous audit.
    pub(crate) fn window_dataset(
        generations: &[Arc<Self>],
        symbol: &str,
        prior: (f64, InformationState),
        caveats: Vec<String>,
    ) -> Result<Dataset> {
        let first = generations.first().ok_or("evidence window is empty")?;
        let rebase = |generation: &Self| {
            let mut spec = generation.spec.clone();
            spec.prior_time = prior.0;
            spec.initial.clone_from(&prior.1);
            spec
        };
        let spec = rebase(first);
        let contract = serde_json::to_vec(&spec).map_err(|e| e.to_string())?;
        let mut data = Dataset {
            format: FORMAT.into(), source_kind: "live_window".into(), symbol: symbol.into(),
            spec_sha256: crate::hash(&contract), spec, caveats, inputs: vec![],
            receipt_audit: vec![], sequences: vec![], annotations: vec![], replayed: 0,
            signatures: BTreeMap::new(), breaks: BTreeMap::new(), refused: BTreeMap::new(),
            wire_payloads: BTreeMap::new(),
        };
        for (i, generation) in generations.iter().enumerate() {
            if generation.current.is_some() || generation.sequences.len() != generation.annotations.len() {
                return Err("open or misaligned training generation".into());
            }
            if i != 0 && serde_json::to_vec(&rebase(generation)).map_err(|e| e.to_string())? != contract {
                return Err("training generation specification mismatch".into());
            }
            for (key, value) in &generation.wire_payloads {
                use std::collections::btree_map::Entry;
                match data.wire_payloads.entry(key.clone()) {
                    Entry::Vacant(e) => { e.insert(Arc::clone(value)); }
                    Entry::Occupied(e) if e.get() != value => return Err("conflicting training wire payload".into()),
                    Entry::Occupied(_) => (),
                }
            }
            data.sequences.extend(generation.sequences.iter().map(|s| Sequence {
                prior_time: prior.0, initial: prior.1.clone(), ..s.clone()
            }));
            data.annotations.extend_from_slice(&generation.annotations);
            data.receipt_audit.extend_from_slice(&generation.receipt_audit);
            for (k, n) in &generation.signatures {
                *data.signatures.entry(k.clone()).or_default() += n;
            }
            for (k, n) in &generation.breaks {
                *data.breaks.entry(k.clone()).or_default() += n;
            }
        }
        data.replayed = data.receipt_audit.len() as u64;
        data.validate()?;
        Ok(data)
    }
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
            assembler: Assembler::new(spec)?,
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
    /// An official (rules/time/unavailable) record. Its response is read on
    /// the request path and journaled after stream frames received later, so
    /// its receive time may precede the replay clock; the live Session
    /// applies it at `max(receive_ns, kernel clock)` in WAL order
    /// (`Session::official_at_with_validity`), and so does the export.
    fn official_clock(&mut self, receive_ns: u64) {
        self.last_receive_ns = self.last_receive_ns.max(receive_ns);
        self.replayed += 1;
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
            self.assembler
                .end(&format!("rejected public evidence: {reason}"));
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
        self.assembler.end(reason);
        self.session.disconnect_public(&mut self.engine, reason)?;
        let tap = self.session.set_observation_tap(None);
        self.session = Session::new(self.session.binding.clone(), &self.engine)?;
        self.session.set_observation_tap(tap);
        Ok(())
    }
    fn observe(&mut self, now_ns: u64, raw: Option<&[u8]>) -> Result<()> {
        for batch in self.session.take_tapped() {
            let gap = batch.causal_gap.is_some();
            self.assembler
                .push(&batch.applied_state, &batch, now_ns, raw)?;
            // The sequence ended at the hole. Sources whose stream resumed
            // take a new history origin, as the live lifecycle gives them
            // before its next model epoch, so the records after the hole form
            // a sequence of their own instead of being excluded for the rest
            // of the recording. The receipt above still names the gap.
            if gap && self.engine.state().continuous.is_none() {
                let now_ns = self.engine.state().clock_ns;
                self.engine
                    .apply(mm_core::engine::Event::PublicHistoryOrigin { now_ns })?;
            }
        }
        Ok(())
    }
    pub fn finish(
        mut self,
        source_kind: &str,
        symbol: &str,
        inputs: Vec<Input>,
    ) -> Result<Dataset> {
        self.assembler.end("end_of_recording");
        self.assembler.dataset(
            source_kind,
            symbol,
            inputs,
            self.replayed,
            self.refused,
            replay_caveats(),
        )
    }
}

fn replay_caveats() -> Vec<String> {
    vec![
        "replayed public recording; not verified against a live venue as an order outcome".into(),
        "model clock is exact integer receive_ns minus the fixed spec.time_origin_ns, then converted to relative seconds; the export uses receive time for apply time".into(),
        "every record is conditioned on the release's initial flow (no decisions in a public recording)".into(),
    ]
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
                exporter.assembler.note("maximum_records_reached");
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
                    let before = exporter.assembler.receipt_audit.len();
                    exporter.observe(applied, None)?;
                    // The clock query's receipt carries its offset bounds:
                    // the evidence that turns receive − exchange time into
                    // a delivery delay (#96).
                    if let Some(offset) = offset {
                        for receipt in &mut exporter.assembler.receipt_audit[before..] {
                            if receipt.source == "official/fapi/v1/time" {
                                Arc::make_mut(receipt).clock_offset_ms = Some(offset);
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
            exporter.assembler.note("torn_final_record_ignored");
        }
    }
    Ok(inputs)
}

/// A dataset as it is handed from the service to its build process: the
/// same content, with each record naming its receipt by position in the
/// receipt audit instead of repeating it. The audit already holds every
/// receipt once; the ordinary encoding writes each a second time inside its
/// record (and the sequence start a third), which is most of its size. The
/// reader shares one allocation between the audit and the record, as the
/// service's own window does.
pub(crate) mod handoff {
    use super::*;

    #[derive(Serialize)]
    struct RecordRef<'a> {
        receipt: usize,
        end: f64,
        flow: &'a str,
        label: &'a Option<String>,
        features: &'a [Option<f64>],
    }
    #[derive(Serialize)]
    struct SequenceRef<'a> {
        prior_time: f64,
        initial_snapshot: &'a InitialSnapshot,
        initial_receipt: usize,
        initial: &'a InformationState,
        start: f64,
        received: Vec<RecordRef<'a>>,
        observation: &'a [FeatureObservation],
        initial_features: &'a [Option<f64>],
    }
    /// Serializes as the hand-off form of the dataset it borrows.
    #[derive(Serialize)]
    pub(crate) struct Outgoing<'a> {
        format: &'a str,
        receipt_audit: &'a [Arc<ReceiptEvidence>],
        wire_payloads: &'a BTreeMap<String, Arc<str>>,
        source_kind: &'a str,
        symbol: &'a str,
        inputs: &'a [Input],
        spec_sha256: &'a str,
        spec: &'a Spec,
        sequences: Vec<SequenceRef<'a>>,
        annotations: &'a [Arc<Vec<Annotation>>],
        signatures: &'a BTreeMap<String, u64>,
        breaks: &'a BTreeMap<String, u64>,
        replayed: u64,
        refused: &'a BTreeMap<String, u64>,
        caveats: &'a [String],
    }
    impl<'a> Outgoing<'a> {
        pub(crate) fn of(dataset: &'a Dataset) -> Result<Self> {
            // By allocation first (the window shares them), by identity
            // otherwise.
            let by_pointer: std::collections::HashMap<*const ReceiptEvidence, usize> = dataset
                .receipt_audit
                .iter()
                .enumerate()
                .map(|(index, receipt)| (Arc::as_ptr(receipt), index))
                .collect();
            let position = |receipt: &Arc<ReceiptEvidence>| -> Result<usize> {
                if let Some(index) = by_pointer.get(&Arc::as_ptr(receipt)) {
                    return Ok(*index);
                }
                dataset
                    .receipt_audit
                    .iter()
                    .position(|other| {
                        other.run_id == receipt.run_id
                            && other.source == receipt.source
                            && other.epoch == receipt.epoch
                            && other.sequence == receipt.sequence
                    })
                    .ok_or_else(|| "training sequence receipt absent from audit".to_string())
            };
            let sequences = dataset
                .sequences
                .iter()
                .map(|sequence| {
                    Ok(SequenceRef {
                        prior_time: sequence.prior_time,
                        initial_snapshot: &sequence.initial_snapshot,
                        initial_receipt: position(&sequence.initial_receipt)?,
                        initial: &sequence.initial,
                        start: sequence.start,
                        received: sequence
                            .received
                            .iter()
                            .map(|record| {
                                Ok(RecordRef {
                                    receipt: position(&record.receipt)?,
                                    end: record.end,
                                    flow: &record.flow,
                                    label: &record.label,
                                    features: &record.features,
                                })
                            })
                            .collect::<Result<_>>()?,
                        observation: &sequence.observation,
                        initial_features: &sequence.initial_features,
                    })
                })
                .collect::<Result<_>>()?;
            Ok(Self {
                format: &dataset.format,
                receipt_audit: &dataset.receipt_audit,
                wire_payloads: &dataset.wire_payloads,
                source_kind: &dataset.source_kind,
                symbol: &dataset.symbol,
                inputs: &dataset.inputs,
                spec_sha256: &dataset.spec_sha256,
                spec: &dataset.spec,
                sequences,
                annotations: &dataset.annotations,
                signatures: &dataset.signatures,
                breaks: &dataset.breaks,
                replayed: dataset.replayed,
                refused: &dataset.refused,
                caveats: &dataset.caveats,
            })
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        receipt: usize,
        end: f64,
        flow: String,
        label: Option<String>,
        features: Vec<Option<f64>>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct IncomingSequence {
        prior_time: f64,
        initial_snapshot: InitialSnapshot,
        initial_receipt: usize,
        initial: InformationState,
        start: f64,
        received: Vec<Record>,
        observation: Vec<FeatureObservation>,
        initial_features: Vec<Option<f64>>,
    }
    /// The hand-off form as read; `into_dataset` restores the dataset.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct Incoming {
        format: String,
        receipt_audit: Vec<Arc<ReceiptEvidence>>,
        wire_payloads: BTreeMap<String, Arc<str>>,
        source_kind: String,
        symbol: String,
        inputs: Vec<Input>,
        spec_sha256: String,
        spec: Spec,
        sequences: Vec<IncomingSequence>,
        annotations: Vec<Arc<Vec<Annotation>>>,
        signatures: BTreeMap<String, u64>,
        breaks: BTreeMap<String, u64>,
        replayed: u64,
        refused: BTreeMap<String, u64>,
        caveats: Vec<String>,
    }
    impl Incoming {
        pub(crate) fn into_dataset(self) -> Result<Dataset> {
            let audit = self.receipt_audit;
            let receipt = |index: usize| -> Result<Arc<ReceiptEvidence>> {
                audit
                    .get(index)
                    .cloned()
                    .ok_or_else(|| "handed-off record names a receipt outside the audit".to_string())
            };
            let sequences = self
                .sequences
                .into_iter()
                .map(|sequence| {
                    Ok(Sequence {
                        prior_time: sequence.prior_time,
                        initial_snapshot: sequence.initial_snapshot,
                        initial_receipt: receipt(sequence.initial_receipt)?,
                        initial: sequence.initial,
                        start: sequence.start,
                        received: Arc::new(
                            sequence
                                .received
                                .into_iter()
                                .map(|record| {
                                    Ok(Received {
                                        receipt: receipt(record.receipt)?,
                                        end: record.end,
                                        flow: record.flow,
                                        label: record.label,
                                        features: record.features,
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?,
                        ),
                        observation: sequence.observation,
                        initial_features: sequence.initial_features,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Dataset {
                format: self.format,
                receipt_audit: audit,
                wire_payloads: self.wire_payloads,
                source_kind: self.source_kind,
                symbol: self.symbol,
                inputs: self.inputs,
                spec_sha256: self.spec_sha256,
                spec: self.spec,
                sequences,
                annotations: self.annotations,
                signatures: self.signatures,
                breaks: self.breaks,
                replayed: self.replayed,
                refused: self.refused,
                caveats: self.caveats,
            })
        }
    }
}
