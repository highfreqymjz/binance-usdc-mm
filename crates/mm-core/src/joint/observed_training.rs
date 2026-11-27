//! Committed observation records and sequence validation for release learning.
use super::{
    qvi::State,
    qvi_runtime::FeatureObservation,
};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Canonical context already known at the sequence start. These values are
/// not measurements at the new packet time and do not replace the model prior.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialSnapshot {
    pub sampled_ns: u64,
    pub canonical_values: Vec<Option<f64>>,
    /// Empty source list means provenance unavailable. Derived coordinates may
    /// have more than one input source, each with its own actual receive time.
    pub sources: Vec<Vec<SourceStamp>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceStamp {
    pub run_id: String,
    pub source: String,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub evidence_sha256: String,
}

/// Evidence for one actual received packet, independent of its fitted label.
/// Canonical atom scales do not claim the precision of the original wire text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptEvidence {
    pub run_id: String,
    pub source: String,
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub applied_ns: u64,
    pub wall_time_ns: u64,
    #[serde(deserialize_with = "required_option")]
    pub exchange_time_ns: Option<u64>,
    pub evidence_sha256: String,
    #[serde(deserialize_with = "required_option")]
    pub public: Option<crate::input::PublicObservation>,
    /// Source cursors are observations about coverage, never proof that an
    /// absent source was covered. Missing source keys remain unknown.
    /// Receipts share the unchanged entries of the one before (the same
    /// `Arc`s): only the sources whose cursor moved are new allocations.
    /// Decoding restores that sharing (`shared_coverage`).
    #[serde(deserialize_with = "shared_coverage")]
    pub public_coverage: std::sync::Arc<std::collections::BTreeMap<std::sync::Arc<str>, std::sync::Arc<CoverageEvidence>>>,
    #[serde(deserialize_with = "required_option")]
    pub causal_gap: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pub training_exclusion: Option<String>,
    /// True only for a value made available by this packet. Stale snapshots
    /// are not repeated measurements. Parallel to the feature binding.
    pub feature_received: Vec<bool>,
    pub canonical_price_decimals: u8,
    pub canonical_quantity_decimals: u8,
    pub canonical_money_decimals: u8,
    pub encoding: SourceEncoding,
    /// Bounds (ms) on server − local wall clock from a `/fapi/v1/time`
    /// query (local send and receive bracket the server stamp). Only on
    /// that query's receipt; what makes receive − exchange times a delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_ms: Option<(i64, i64)>,
}
type CoverageMap = std::sync::Arc<std::collections::BTreeMap<std::sync::Arc<str>, std::sync::Arc<CoverageEvidence>>>;

thread_local! {
    /// The coverage map last decoded on this thread.
    static DECODED_COVERAGE: std::cell::RefCell<Option<CoverageMap>> = const { std::cell::RefCell::new(None) };
}

/// Decode a receipt's coverage and share every entry (and the whole map)
/// equal to the previous receipt's decoded on this thread, as the encoder
/// shared them: a dataset of N receipts then holds the cursors that moved,
/// not N copies of every source's cursor. Values are unchanged.
fn shared_coverage<'de, D>(deserializer: D) -> std::result::Result<CoverageMap, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let decoded: std::collections::BTreeMap<String, CoverageEvidence> = Deserialize::deserialize(deserializer)?;
    Ok(DECODED_COVERAGE.with(|cell| {
        let mut previous = cell.borrow_mut();
        if let Some(map) = previous.as_ref()
            && map.len() == decoded.len()
            && map.iter().zip(&decoded).all(|((key, e), (source, d))| key.as_ref() == source.as_str() && e.as_ref() == d)
        {
            return std::sync::Arc::clone(map);
        }
        let map: CoverageMap = std::sync::Arc::new(
            decoded
                .into_iter()
                .map(|(source, d)| {
                    if let Some((key, e)) = previous.as_ref().and_then(|map| map.get_key_value(source.as_str()))
                        && e.as_ref() == &d
                    {
                        return (std::sync::Arc::clone(key), std::sync::Arc::clone(e));
                    }
                    (std::sync::Arc::from(source.as_str()), std::sync::Arc::new(d))
                })
                .collect(),
        );
        *previous = Some(std::sync::Arc::clone(&map));
        map
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageEvidence {
    pub epoch: u64,
    pub history_incomplete: bool,
    pub last_receive_ns: u64,
    #[serde(deserialize_with = "required_option")]
    pub gap: Option<crate::input::PublicGap>,
    #[serde(deserialize_with = "required_option")]
    pub native_sequence: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub reconstruction_until: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub reconstruction_started_ns: Option<u64>,
    pub missing_native_sequences: std::collections::BTreeSet<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SourceEncoding {
    /// Content-addressed original UTF-8 bytes in Dataset.wire_payloads.
    /// Their original decimal strings, timestamp meanings and batch structure
    /// are preserved; no inferred floating precision is substituted.
    RawJson { sha256: String },
    /// Canonical frames retain atom units but cannot recover the source's
    /// original decimal strings. Explicitly unavailable, not exact precision.
    CanonicalOnly { reason: String },
}
fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
impl ReceiptEvidence {
    pub fn validate(&self, features: &[Option<f64>]) -> Result<()> {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if self.run_id.is_empty()
            || self.source.is_empty()
            || self.epoch == 0
            || self.sequence == 0
            || self.applied_ns < self.receive_ns
            || !hash(&self.evidence_sha256)
            || self.feature_received.len() != features.len()
            || self
                .feature_received
                .iter()
                .zip(features)
                .any(|(received, value)| *received != value.is_some())
            || [
                self.canonical_price_decimals,
                self.canonical_quantity_decimals,
                self.canonical_money_decimals,
            ]
            .iter()
            .any(|scale| *scale > 18)
        {
            return Err("invalid training receipt identity, clock, units or feature mask".into());
        }
        if let Some(public) = &self.public {
            if public.stream.source() != self.source
                || public.epoch != self.epoch
                || public.raw_sha256 != self.evidence_sha256
                || public.sampled_receive_ns.is_some_and(|sampled| sampled > self.receive_ns)
                || public.stream == crate::input::PublicStream::Mark
                    && public.transaction_ms.is_some()
            {
                return Err("training public source provenance mismatch".into());
            }
        } else if self.source.starts_with("public/") && self.causal_gap.is_none() {
            return Err("training public receipt lacks typed provenance".into());
        }
        match &self.encoding {
            SourceEncoding::RawJson { sha256 }
                if !hash(sha256) || *sha256 != self.evidence_sha256 =>
            {
                return Err("training wire evidence hash mismatch".into());
            }
            SourceEncoding::CanonicalOnly { reason } if reason.trim().is_empty() => {
                return Err("training canonical encoding lacks unavailable reason".into());
            }
            _ => {}
        }
        for cursor in self.public_coverage.values() {
            if cursor.epoch == 0 || cursor.last_receive_ns > self.applied_ns {
                return Err("invalid training source coverage clock".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Received {
    /// Shared with the dataset's receipt audit: one allocation per packet.
    pub receipt: std::sync::Arc<ReceiptEvidence>,
    pub end: f64,
    /// Action actually in effect on the preceding interval, not a fitted label.
    pub flow: String,
    /// None is an observed timer/censoring boundary with no received event.
    pub label: Option<String>,
    /// Received value of every bound feature at `end`, as the live session
    /// read it (`Artifact::observed_features`); None for an unobserved one.
    /// Always present and sized to every bound feature. Only a model with
    /// no bound features may use an explicit empty vector.
    pub features: Vec<Option<f64>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    pub prior_time: f64,
    pub initial_snapshot: InitialSnapshot,
    pub initial_receipt: std::sync::Arc<ReceiptEvidence>,
    /// The released prior before its first conditioning.
    pub initial: State,
    pub start: f64,
    /// Shared: a closed sequence is immutable, and a dataset cut from the
    /// live window under another prior reads the same records.
    pub received: std::sync::Arc<Vec<Received>>,
    /// Observation rule of every bound feature (`Artifact::observation_rules`).
    /// Always present, including an explicit empty vector for zero features.
    pub observation: Vec<FeatureObservation>,
    /// Features received at `start`, conditioning `initial` as the live
    /// prior is conditioned. Always present and sized to the bound features.
    pub initial_features: Vec<Option<f64>>,
}
impl Sequence {
    pub fn validate_feature_dimension(&self, features: usize) -> Result<()> {
        self.initial_receipt.validate(&self.initial_features)?;
        if !self.prior_time.is_finite()
            || self.prior_time < 0.0
            || self.initial_snapshot.sampled_ns != self.initial_receipt.receive_ns
            || self.initial_snapshot.canonical_values.len() != features
            || self.initial_snapshot.sources.len() != features
            || self
                .initial_snapshot
                .canonical_values
                .iter()
                .flatten()
                .any(|x| !x.is_finite())
            || self
                .initial_snapshot
                .sources
                .iter()
                .flatten()
                .any(|source| {
                    source.source.is_empty() || source.receive_ns > self.initial_snapshot.sampled_ns
                })
        {
            return Err("invalid initial training context or prior clock".into());
        }
        for received in self.received.iter() {
            received.receipt.validate(&received.features)?;
        }
        if self.observation.len() != features
            || self.initial_features.len() != features
            || self.received.iter().any(|r| r.features.len() != features)
        {
            return Err("observed sequence feature dimension mismatch".into());
        }
        if self.observation.iter().any(|rule| matches!(rule,
            FeatureObservation::Predicted { tolerance } if !tolerance.is_finite() || *tolerance < 0.0))
            || self.initial_features.iter()
                .chain(self.received.iter().flat_map(|r| &r.features))
                .flatten().any(|value| !value.is_finite())
        {
            return Err("invalid observed feature value or prediction tolerance".into());
        }
        Ok(())
    }
}
