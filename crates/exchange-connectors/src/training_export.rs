//! Assemble observed training sequences from committed live evidence.
use crate::Result;
use mm_core::{
    contracts::{SupportDomain, delivered, delivered_projection},
    joint::{
        hawkes::EventKind,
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
/// kernel: the model lifecycle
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
    /// The coverage map of the last receipt, shared by the next receipt's
    /// entries that did not change (never persisted: a memory layout only).
    #[serde(skip)]
    coverage: Option<Arc<BTreeMap<Arc<str>, Arc<CoverageEvidence>>>>,
}

/// One canonical aggregate trade message, in exchange lot units.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTradeMark {
    pub native_sequence: u64,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
    pub price_atoms: i64,
    pub side: i8,
    pub lots: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_quantity_atoms: Option<i64>,
}
impl PublicTradeMark {
    pub(crate) fn hawkes_kind(self) -> Result<EventKind> {
        match self.side {
            1 => Ok(EventKind::ConsumeAsk),
            -1 => Ok(EventKind::ConsumeBid),
            _ => Err("public aggregate trade has an invalid aggressor side".into()),
        }
    }
}

/// A committed public receipt with its receive clock and native trade mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicEvent {
    pub end: f64,
    pub receive_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_receive_ns: Option<u64>,
    pub trade: Option<PublicTradeMark>,
    pub imbalance: Option<f64>,
}
impl PublicEvent {
    /// Continuous trade likelihood needs an acquisition time preserved exactly
    /// in the ordered receipt, with strict progress within the covered run.
    pub(crate) fn continuous_trade_time(&self, previous: &mut Option<u64>) -> bool {
        let sampled = self.sampled_receive_ns;
        let resolved = sampled.is_some_and(|ns| {
            ns == self.receive_ns && previous.is_none_or(|before| ns > before)
        });
        *previous = (*previous).max(sampled);
        resolved
    }

    pub fn aggressor_counts(&self) -> [u64; 2] {
        match self.trade.map(|trade| trade.side) {
            Some(1) => [1, 0],
            Some(-1) => [0, 1],
            _ => [0, 0],
        }
    }
}
/// One uninterrupted observed sequence as the public fits read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicRun {
    pub start: f64,
    /// Last observed covariate at the left edge after trimming.
    #[serde(default)]
    pub start_imbalance: Option<f64>,
    /// Largest known pre-sort trade time before the retained receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_sampled_trade_ns: Option<u64>,
    pub events: Arc<std::collections::VecDeque<PublicEvent>>,
}
/// A coverage segment seen while releasing one committed receipt.
pub(crate) struct PublicPiece {
    pub start: f64,
    pub continues: bool,
    pub event: Option<PublicEvent>,
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

impl Assembler {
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
            coverage: None,
        })
    }
    /// Releases the single committed receipt immediately after its public
    /// gating step, retaining the sequence and source coverage for the next push.
    pub(crate) fn take_public(
        &mut self,
        imbalance_axis: usize,
        frame: &mm_core::input::Frame,
        lot: i64,
    ) -> Result<Vec<PublicPiece>> {
        self.annotations.clear();
        let continued = self.continued;
        let current = self.current.as_mut().map(|(sequence, notes)| {
            let boundary = (!continued && sequence.initial_receipt.run_id == frame.run_id
                && sequence.initial_receipt.source == frame.source
                && sequence.initial_receipt.epoch == frame.epoch
                && sequence.initial_receipt.sequence == frame.sequence
                && sequence.initial_receipt.evidence_sha256 == frame.evidence_hash)
                .then(|| {
                    let features = &sequence.initial_snapshot.canonical_values;
                    (Arc::clone(&sequence.initial_receipt), features.get(imbalance_axis).copied().flatten())
                });
            notes.clear();
            (sequence.start, std::mem::take(&mut sequence.received), boundary)
        });
        let mut pieces = Vec::with_capacity(self.sequences.len() + usize::from(current.is_some()));
        let mut accepted = false;
        let completed = self.sequences.drain(..)
            .map(|sequence| (sequence.start, sequence.received, None));
        for (start, records, boundary) in completed.chain(current) {
            let observation = boundary.iter()
                .map(|(receipt, imbalance)| (receipt.as_ref(), start, *imbalance))
                .chain(records.iter().map(|record| (
                    record.receipt.as_ref(),
                    record.end,
                    record.features.get(imbalance_axis).copied().flatten(),
                )));
            let mut event = None;
            for (receipt, end, imbalance) in observation {
                if accepted
                    || receipt.run_id != frame.run_id
                    || receipt.source != frame.source
                    || receipt.epoch != frame.epoch
                    || receipt.sequence != frame.sequence
                    || receipt.evidence_sha256 != frame.evidence_hash
                {
                    return Err("public window record differs from the committed receipt".into());
                }
                accepted = true;
                let mark = if let Some(trade) = frame.joint_aggregate_trade()? {
                    if lot <= 0 || trade.quantity % lot != 0 {
                        return Err("invalid canonical trade mark in public window".into());
                    }
                    let identity = receipt.public.as_ref()
                        .ok_or("accepted aggregate trade has no public source identity")?;
                    Some(PublicTradeMark {
                        native_sequence: trade.trade_id,
                        event_ms: identity.event_ms,
                        transaction_ms: identity.transaction_ms,
                        price_atoms: trade.price,
                        side: trade.side,
                        lots: trade.quantity / lot,
                        normal_quantity_atoms: trade.normal_quantity,
                    })
                } else {
                    None
                };
                event = Some(PublicEvent {
                    end,
                    receive_ns: frame.receive_ns,
                    sampled_receive_ns: receipt.public.as_ref().and_then(|public| public.sampled_receive_ns),
                    trade: mark,
                    imbalance,
                });
            }
            pieces.push(PublicPiece {
                start,
                continues: pieces.is_empty() && self.continued,
                event,
            });
        }
        self.continued = self.current.is_some();
        self.receipt_audit.clear();
        self.wire_payloads.clear();
        self.wire_bytes = 0;
        self.signatures.clear();
        self.records = 0;
        self.aggressor_events = [0; 2];
        Ok(pieces)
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
    /// Sequence breaks and notes so far, by reason.
    pub fn breaks(&self) -> &BTreeMap<String, u64> {
        &self.breaks
    }
    pub(crate) fn has_open_run(&self) -> bool {
        self.current.is_some()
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
    /// The public source cursors of `state` as receipt coverage, reusing
    /// the previous receipt's entry (and the whole map) where unchanged.
    fn share_coverage(&mut self, state: &mm_core::engine::State) -> Arc<BTreeMap<Arc<str>, Arc<CoverageEvidence>>> {
        let previous = self.coverage.as_ref();
        let same = |c: &mm_core::input::PublicCursor, e: &CoverageEvidence| {
            e.epoch == c.epoch
                && e.history_incomplete == c.history_incomplete
                && e.last_receive_ns == c.last_receive_ns
                && e.gap == c.gap
                && e.native_sequence == c.native_sequence
                && e.reconstruction_until == c.reconstruction_until
                && e.reconstruction_started_ns == c.reconstruction_started_ns
                && e.missing_native_sequences == c.missing_native_sequences
        };
        let unchanged = previous.is_some_and(|map| {
            map.len() == state.public_sources.len()
                && map.iter().zip(&state.public_sources).all(|((key, e), (source, c))| {
                    key.as_ref() == source.as_str() && same(c, e)
                })
        });
        if unchanged && let Some(map) = previous {
            return Arc::clone(map);
        }
        let map: BTreeMap<Arc<str>, Arc<CoverageEvidence>> = state
            .public_sources
            .iter()
            .map(|(source, c)| {
                if let Some((key, e)) = previous.and_then(|map| map.get_key_value(source.as_str()))
                    && same(c, e)
                {
                    return (Arc::clone(key), Arc::clone(e));
                }
                (
                    Arc::from(source.as_str()),
                    Arc::new(CoverageEvidence {
                        epoch: c.epoch,
                        history_incomplete: c.history_incomplete,
                        last_receive_ns: c.last_receive_ns,
                        gap: c.gap.clone(),
                        native_sequence: c.native_sequence,
                        reconstruction_until: c.reconstruction_until,
                        reconstruction_started_ns: c.reconstruction_started_ns,
                        missing_native_sequences: c.missing_native_sequences.clone(),
                    }),
                )
            })
            .collect();
        let map = Arc::new(map);
        self.coverage = Some(Arc::clone(&map));
        map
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
            public_coverage: self.share_coverage(state),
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
        self.push_receipt(state, batch, now_ns, raw, true)
    }
    pub(crate) fn push_public(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::TappedBatch,
    ) -> Result<()> {
        self.push_receipt(state, batch, batch.apply_ns, None, false)
    }
    fn push_receipt(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::TappedBatch,
        now_ns: u64,
        raw: Option<&[u8]>,
        retain_dataset: bool,
    ) -> Result<()> {
        let mut owned = Some(self.receipt_evidence(state, batch, raw)?);
        let mut shared = None;
        if let Err(reason) =
            self.accept(state, batch, now_ns, &mut owned, &mut shared, retain_dataset)
        {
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
        if retain_dataset {
            self.receipt_audit.push(Arc::clone(&receipt));
        }
        self.newest_by_source.insert(receipt.source.clone(), receipt);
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
        retain_dataset: bool,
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
        let project = if retain_dataset { delivered } else { delivered_projection };
        let mut received = project(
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
            return Ok(());
        };
        let label = match &self.spec.batch_labels {
            None => Some(batch.signature.clone()),
            Some(map) => map
                .get(&batch.signature)
                .ok_or("received batch outside released observation schema")?
                .clone(),
        };
        if let Some(last) = self.last_time {
            if !last.is_finite() || !received.time.is_finite() || received.time < last {
                return Err("duplicate or backward continuous evidence".into());
            }
            if received.time == last && label.is_none() {
                return Ok(());
            }
        }
        // The open sequence is the only holder: this appends in place.
        Arc::make_mut(&mut sequence.received).push(Received {
            receipt,
            end: received.time,
            flow: self.spec.initial_flow.clone(),
            label,
            features,
        });
        self.last_time = Some(received.time);
        if !retain_dataset {
            return Ok(());
        }
        notes.push(Annotation {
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
        });
        *self.signatures.entry(batch.signature.clone()).or_default() += 1;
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

pub(crate) mod handoff;
