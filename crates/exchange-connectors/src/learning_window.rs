//! Assemble the Learner's fitting window from committed live evidence.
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
                    "learning window needs one observation rule per feature, a flow and a market age bound"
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
#[derive(Serialize)]
struct EmptyWirePayloads {}

#[derive(Serialize)]
pub struct Dataset {
    format: &'static str,
    /// Every tapped packet, including gaps and packets excluded from scoring.
    pub receipt_audit: Vec<Arc<ReceiptEvidence>>,
    /// Existing canonical-window fingerprints include an empty wire map.
    wire_payloads: EmptyWirePayloads,
    pub source_kind: String,
    pub symbol: String,
    /// Existing evidence identities include an empty list of external inputs.
    inputs: [(); 0],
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
/// Calibration inputs projected from a validated, fully identified window.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FitWindow {
    pub time_origin_ns: u64,
    pub features_sha256: String,
    pub schema: Schema,
    pub source_sha256: String,
    pub signatures: Vec<String>,
    pub split_time: f64,
    pub last_record_time: f64,
    pub record_count: usize,
    pub receipt_count: usize,
    #[serde(skip)]
    pub mark_series: Vec<Vec<(f64, f64)>>,
}

impl Dataset {
    pub(crate) fn into_fit_window(
        self,
        holdout_fraction: f64,
        public_market: &impl Serialize,
    ) -> Result<FitWindow> {
        use mm_core::joint::controller::fingerprint;
        let times: Vec<_> = self.sequences.iter()
            .flat_map(|sequence| sequence.received.iter().map(|record| record.end))
            .collect();
        let record_count = times.len();
        let last_record_time = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let split_time = crate::release_calibration::split_of(times, holdout_fraction)?
            .ok_or("dataset too short for a train/held-out split")?;
        let source_sha256 = fingerprint(&(&self.inputs, public_market))?;
        let features_sha256 = fingerprint(&self.spec.features)?;
        let mark_series = self.sequences.into_iter().zip(self.annotations)
            .map(|(sequence, notes)| {
                sequence.received.iter().zip(notes.iter())
                    .filter_map(|(record, note)| {
                        let mark = note.mark_ticks?;
                        mm_core::observation::kinds(&note.signature)
                            .split('+').any(|kind| kind == "mark")
                            .then_some((record.end, mark))
                    })
                    .collect()
            })
            .collect();
        Ok(FitWindow {
            time_origin_ns: self.spec.time_origin_ns,
            features_sha256,
            schema: self.spec.schema,
            source_sha256,
            signatures: self.signatures.into_keys().collect(),
            split_time,
            last_record_time,
            record_count,
            receipt_count: self.receipt_audit.len(),
            mark_series,
        })
    }
}

pub const FORMAT: &str = "mm-training-dataset-v3";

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
    /// Check the evidence assembled from the retained receipt generations.
    fn validate(&self) -> Result<()> {
        self.spec.validate()?;
        if self.annotations.len() != self.sequences.len() {
            return Err("training annotation/sequence dimensions differ".into());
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

/// Applies the shared receipt gates to live Core batches. Only lifecycle
/// fitting retains full sequences and receipt audits.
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
    records: u64,
    /// Accepted exchange-timed aggressor trades by side for window progress.
    aggressor_events: [u64; 2],
    /// Coverage origin for the public Learner's receipt-only gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_start: Option<f64>,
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
    /// Core rejected continuous time at the authoritative pre-receipt cut.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub core_trade_clock_rejected: bool,
    pub trade: Option<PublicTradeMark>,
    pub imbalance: Option<f64>,
}
impl PublicEvent {
    /// Continuous trade likelihood needs an acquisition time preserved exactly
    /// in the ordered receipt, with strict progress within the covered run.
    pub(crate) fn continuous_trade_time(&self, previous: &mut Option<u64>) -> bool {
        let sampled = self.sampled_receive_ns;
        let resolved = !self.core_trade_clock_rejected && sampled.is_some_and(|ns| {
            ns == self.receive_ns && previous.is_none_or(|before| ns > before)
        });
        *previous = (*previous).max(sampled);
        resolved
    }

    /// Batch-qualified trade time. Equal sampled receive times remain in the
    /// same unordered observation batch and therefore do not invalidate the
    /// prospective score.
    pub(crate) fn batch_trade_time(&self, previous: &mut Option<u64>) -> bool {
        let sampled = self.sampled_receive_ns;
        let before = *previous;
        let resolved = !self.core_trade_clock_rejected && sampled.is_some_and(|ns| {
            ns == self.receive_ns && before.is_none_or(|value| ns >= value)
        });
        *previous = match (before, sampled) {
            (Some(before), Some(ns)) => Some(before.max(ns)),
            (None, Some(ns)) => Some(ns),
            (before, None) => before,
        };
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
/// One accepted public receipt and the coverage run that contains it.
pub(crate) struct PublicPiece {
    pub start: f64,
    pub continues: bool,
    pub event: PublicEvent,
}

struct PublicSample {
    start: f64,
    end: f64,
    imbalance: Option<f64>,
    continues: bool,
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

impl Assembler {
    pub fn new(spec: Spec) -> Result<Self> {
        spec.validate()?;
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
            records: 0,
            aggressor_events: [0; 2],
            public_start: None,
            coverage: None,
        })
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
    /// Accepted records with an exchange-timed aggressor trade, buy and sell.
    pub fn aggressor_events(&self) -> [u64; 2] {
        self.aggressor_events
    }
    /// Sequence breaks and notes so far, by reason.
    pub fn breaks(&self) -> &BTreeMap<String, u64> {
        &self.breaks
    }
    /// Transfer the coverage origin from existing public checkpoints.
    /// Their open sequence contains only the receipt that started coverage.
    pub(crate) fn restore_public_gate(&mut self) -> Result<()> {
        if let Some((sequence, notes)) = self.current.take() {
            if self.public_start.is_some() || !sequence.received.is_empty() || !notes.is_empty() {
                return Err("invalid public checkpoint coverage state".into());
            }
            self.public_start = Some(sequence.start);
        }
        match (self.public_start, self.last_time) {
            (None, None) => Ok(()),
            (Some(start), Some(last)) if start.is_finite() && start >= 0.0
                && last.is_finite() && last >= start => Ok(()),
            _ => Err("invalid public checkpoint coverage times".into()),
        }
    }
    pub(crate) fn has_open_run(&self) -> bool {
        self.public_start.is_some()
    }
    pub fn end(&mut self, reason: &str) {
        count(&mut self.breaks, reason);
        self.public_start = None;
        if let Some((sequence, notes)) = self.current.take() {
            if sequence.received.is_empty() {
                count(&mut self.breaks, "sequence_without_records_dropped");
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
        batch: &crate::session::LearningReceipt<'_>,
    ) -> Result<ReceiptEvidence> {
        let frame = batch.frame;
        let public = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) => Some(value.clone()),
            _ => None,
        });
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
            encoding: SourceEncoding::CanonicalOnly {
                reason: "original source bytes are unavailable at canonical ingress".into(),
            },
            clock_offset_ms: None,
        })
    }
    /// One committed batch with the Core state it left. A batch the gates
    /// refuse ends the sequence; its receipt is retained either way. An
    /// error is a capacity or evidence-identity failure of the dataset itself.
    pub fn push(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
    ) -> Result<()> {
        self.push_receipt(state, batch, None).map(|_| ())
    }
    pub(crate) fn push_public(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        imbalance_axis: usize,
        core_trade_clock_rejected: bool,
    ) -> Result<Option<PublicPiece>> {
        let sample = self.push_receipt(state, batch, Some(imbalance_axis))?;
        let Some(sample) = sample else {
            return Ok(None);
        };
        let frame = batch.frame;
        let receipt = self.newest_by_source.get(&frame.source)
            .ok_or("accepted public receipt has no source entry")?;
        let trade = if let Some(trade) = frame.joint_aggregate_trade()? {
            let lot = state.config.contract.units().lot;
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
        Ok(Some(PublicPiece {
            start: sample.start,
            continues: sample.continues,
            event: PublicEvent {
                end: sample.end,
                receive_ns: frame.receive_ns,
                sampled_receive_ns: receipt.public.as_ref().and_then(|public| public.sampled_receive_ns),
                core_trade_clock_rejected: trade.is_some() && core_trade_clock_rejected,
                trade,
                imbalance: sample.imbalance,
            },
        }))
    }
    fn push_receipt(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        public_axis: Option<usize>,
    ) -> Result<Option<PublicSample>> {
        let mut owned = Some(self.receipt_evidence(state, batch)?);
        let mut shared = None;
        let public_sample = match self.accept(state, batch, &mut owned, &mut shared, public_axis) {
            Ok(sample) => sample,
            Err(reason) => {
                self.end(&reason);
                None
            }
        };
        // A record took the receipt as a shared allocation; a refused batch
        // left it owned. Either way the audit holds the same one.
        let receipt = match (shared, owned) {
            (Some(shared), _) => shared,
            (None, Some(owned)) => Arc::new(owned),
            (None, None) => return Err("training receipt lost during acceptance".into()),
        };
        self.epoch_by_run_source.entry(receipt.run_id.clone()).or_default()
            .insert(receipt.source.clone(), receipt.epoch);
        if public_axis.is_none() {
            self.receipt_audit.push(Arc::clone(&receipt));
        }
        self.newest_by_source.insert(receipt.source.clone(), receipt);
        Ok(public_sample)
    }
    /// The session's model-ingestion gates, in its order.
    fn accept(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        owned: &mut Option<ReceiptEvidence>,
        shared: &mut Option<Arc<ReceiptEvidence>>,
        public_axis: Option<usize>,
    ) -> Result<Option<PublicSample>> {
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
                Some(h) => h.book.is_healthy(batch.apply_ns),
                None => state.book.invalid.is_none(),
            };
        if !inputs {
            // Online: nothing is filtered, the posterior waits.
            self.end("market_inputs_unavailable");
            return Ok(None);
        }
        let project = if public_axis.is_none() { delivered } else { delivered_projection };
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
        let initial_snapshot = (public_axis.is_none() && self.current.is_none()).then(|| InitialSnapshot {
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
        let initial_imbalance = public_axis.and_then(|axis| canonical_values.get(axis).copied().flatten());
        let mut features = canonical_values;
        let packet = PacketFacts::from_frame(batch.frame);
        let binds_mark = self.spec.features.iter().any(|f| matches!(f, Feature::MarkPrice));
        for (index, (feature, value)) in self.spec.features.iter().zip(&mut features).enumerate() {
            if !packet.observes(feature) || binds_mark && matches!(feature, Feature::QuoteEdge { .. })
            {
                *value = None;
            }
            receipt.feature_received[index] = value.is_some();
        }
        receipt.validate(&features)?;
        if self.last_time.is_some_and(|last| {
            !last.is_finite() || !received.time.is_finite() || received.time < last
        }) {
            return Err("duplicate or backward continuous evidence".into());
        }
        self.last_time = Some(received.time);
        if let Some(axis) = public_axis {
            let continues = self.public_start.is_some();
            let start = *self.public_start.get_or_insert(received.time);
            if !continues {
                count(&mut self.breaks, "prior");
            }
            return Ok(Some(PublicSample {
                start,
                end: received.time,
                imbalance: if continues { features.get(axis).copied().flatten() } else { initial_imbalance },
                continues,
            }));
        }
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
            count(&mut self.breaks, "prior");
            return Ok(None);
        };
        let (signature, content) = batch.classification(&self.spec.schema);
        // The open sequence is the only holder: this appends in place.
        Arc::make_mut(&mut sequence.received).push(Received {
            receipt,
            end: received.time,
            flow: self.spec.initial_flow.clone(),
            label: Some(signature.clone()),
            features,
        });
        if batch.frame.exchange_time_ns.is_some()
            && let Some(content) = &content
        {
            for (count, trade) in self.aggressor_events.iter_mut().zip(&content.trades) {
                *count += u64::from(trade.is_some());
            }
        }
        notes.push(Annotation {
            signature: signature.clone(),
            content,
            mark_ticks: if packet.mark {
                state
                    .official_mark
                    .as_ref()
                    .map(|m| m.price_atoms as f64 / state.config.contract.units().tick as f64)
            } else {
                None
            },
        });
        *self.signatures.entry(signature).or_default() += 1;
        self.records += 1;
        Ok(None)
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
            format: FORMAT, source_kind: "live_window".into(), symbol: symbol.into(),
            spec_sha256: crate::hash(&contract), spec, caveats, inputs: [],
            receipt_audit: vec![], sequences: vec![], annotations: vec![], replayed: 0,
            signatures: BTreeMap::new(), breaks: BTreeMap::new(), refused: BTreeMap::new(),
            wire_payloads: EmptyWirePayloads {},
        };
        for (i, generation) in generations.iter().enumerate() {
            if generation.current.is_some() || generation.sequences.len() != generation.annotations.len() {
                return Err("open or misaligned training generation".into());
            }
            if i != 0 && serde_json::to_vec(&rebase(generation)).map_err(|e| e.to_string())? != contract {
                return Err("training generation specification mismatch".into());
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
