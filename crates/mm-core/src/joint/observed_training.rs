//! Observed-event likelihood and fitting on a finite LOCAL execution model.
//! No latent whole-market event paths, smoothing labels, or trade actions are
//! reconstructed. Fixed delivery batches require their own observation law;
//! this API accepts event-driven observations and right-censored intervals.
use super::{
    belief_qvi::{Affine, Model, Propagation},
    numeric::{Fit, FitOptions, minimize},
    qvi::State,
    qvi_runtime::FeatureObservation,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub public_coverage: std::collections::BTreeMap<String, CoverageEvidence>,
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub receipt: ReceiptEvidence,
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
    pub initial_receipt: ReceiptEvidence,
    /// The released prior before its first conditioning.
    pub initial: State,
    pub start: f64,
    pub received: Vec<Received>,
    /// Observation rule of every bound feature (`Artifact::observation_rules`).
    /// Always present, including an explicit empty vector for zero features.
    pub observation: Vec<FeatureObservation>,
    /// Features received at `start`, conditioning `initial` as the live
    /// prior is conditioned. Always present and sized to the bound features.
    pub initial_features: Vec<Option<f64>>,
}
impl Sequence {
    /// Offline scoring and calibration must use the complete observation
    /// contract of the same information state as live conditioning.
    pub(crate) fn validate_observations(&self, model: &Model) -> Result<()> {
        if self.prior_time != self.start {
            return Err(
                "initial training prior requires propagation or reconditioning to sequence start"
                    .into(),
            );
        }
        let posterior = model
            .hidden_states
            .checked_sub(1)
            .ok_or("observed model has no hidden state")?;
        let features = model
            .dimension
            .checked_sub(posterior)
            .ok_or("observed model dimension excludes its posterior")?;
        self.validate_feature_dimension(features)
    }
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
        for received in &self.received {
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Score {
    pub log_likelihood: f64,
    pub events: usize,
    pub intervals: usize,
    pub final_states: Vec<State>,
    /// Log-likelihood of each received record, in order across sequences:
    /// the value the live kernel records for the same batch
    /// (`State::continuous_likelihood`).
    #[serde(default)]
    pub per_interval: Vec<f64>,
}
/// Scores observed sequences on the same information path as the live
/// kernel (audit B3): each record's likelihood is computed from the posterior
/// conditioned on every earlier received feature value, and the record's own
/// features then condition the posterior through
/// [`super::qvi_runtime::condition_values`]. A scheduled batch law is clocked
/// by labelled batches only: an unlabelled record on it carries no batch step
/// and no likelihood, only its features, as online.
pub fn score(
    model: &Model,
    data: &[Sequence],
    options: &Propagation,
    maximum_intervals: usize,
) -> Result<Score> {
    model.validate()?;
    if data.is_empty() || maximum_intervals == 0 {
        return Err("empty observed data or interval budget".into());
    }
    let mut report = Score {
        log_likelihood: 0.,
        events: 0,
        intervals: 0,
        final_states: vec![],
        per_interval: vec![],
    };
    for sequence in data {
        model.probabilities(&sequence.initial)?;
        sequence.validate_observations(model)?;
        if !sequence.start.is_finite() || sequence.received.is_empty() {
            return Err("invalid observed sequence".into());
        }
        let condition = |state: &State, features: &[Option<f64>]| -> Result<State> {
            super::qvi_runtime::condition_values(model, &sequence.observation, state, features)
        };
        let mut state = condition(&sequence.initial, &sequence.initial_features)?;
        let mut time = sequence.start;
        let mut batch_time = sequence.start;
        for received in &sequence.received {
            if report.intervals == maximum_intervals {
                return Err("observation interval capacity exceeded".into());
            }
            let scheduled = model
                .modes
                .get(state.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == received.flow))
                .is_some_and(|f| f.scheduled.is_some());
            if !super::belief_qvi::evidence_step(
                time,
                received.end,
                received.label.as_deref(),
                scheduled,
            )? {
                return Err("zero-length observation interval without an event".into());
            }
            let (next, likelihood) = match (scheduled, received.label.as_deref()) {
                (true, None) => (state.clone(), 0.0),
                (true, label) => model.receive(
                    &state,
                    &received.flow,
                    batch_time,
                    received.end,
                    label,
                    options,
                )?,
                (false, label) => {
                    model.receive(&state, &received.flow, time, received.end, label, options)?
                }
            };
            if received.label.is_some() {
                batch_time = received.end;
            }
            state = condition(&next, &received.features)?;
            report.log_likelihood += likelihood;
            report.per_interval.push(likelihood);
            if received.label.is_some() {
                report.events += 1;
            }
            if !report.log_likelihood.is_finite() {
                return Err("observed likelihood overflow".into());
            }
            report.intervals += 1;
            time = received.end;
        }
        report.final_states.push(state);
    }
    Ok(report)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Transition {
    Scheduled {
        label: String,
        source: usize,
        destination: usize,
    },
    Hidden {
        source: usize,
        destination: usize,
    },
    Received {
        label: String,
        source: usize,
        destination: usize,
    },
}
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Constraint {
    #[default]
    Nonnegative,
    Signed,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RateField {
    #[serde(default)]
    pub constraint: Constraint,
    pub mode: usize,
    pub flow: String,
    pub transition: Transition,
    /// None selects the intercept; Some selects a nonnegative feature weight.
    pub coefficient: Option<usize>,
}
impl RateField {
    fn field<'a>(&self, model: &'a mut Model) -> Result<&'a mut f64> {
        let flows = &mut model
            .modes
            .get_mut(self.mode)
            .ok_or("unknown fitted local flow")?
            .flows;
        self.field_in(flows)
    }
    /// The addressed parameter among the flows of mode `self.mode` (of a
    /// compiled model or of a compiler program before its attachments).
    pub fn field_in<'a>(
        &self,
        flows: &'a mut [super::belief_qvi::FlowSpec],
    ) -> Result<&'a mut f64> {
        let flow = flows
            .iter_mut()
            .find(|f| f.id == self.flow)
            .ok_or("unknown fitted local flow")?;
        let (matrix, source, destination) = match &self.transition {
            Transition::Scheduled {
                label,
                source,
                destination,
            } => {
                let law = flow
                    .scheduled
                    .as_mut()
                    .ok_or("fitted flow has no scheduled law")?;
                let mark = law
                    .observations
                    .iter_mut()
                    .find(|m| &m.label == label)
                    .ok_or("unknown fitted scheduled mark")?;
                (&mut mark.kernel, *source, *destination)
            }
            Transition::Hidden {
                source,
                destination,
            } => {
                if source == destination {
                    return Err("hidden generator diagonal is not a free parameter".into());
                }
                (&mut flow.hidden_rates, *source, *destination)
            }
            Transition::Received {
                label,
                source,
                destination,
            } => {
                let mark = flow
                    .observations
                    .iter_mut()
                    .find(|m| &m.label == label)
                    .ok_or("unknown fitted observation mark")?;
                (&mut mark.kernel, *source, *destination)
            }
        };
        let field: &mut Affine = matrix
            .get_mut(source)
            .and_then(|r| r.get_mut(destination))
            .ok_or("unknown fitted local transition")?;
        match self.coefficient {
            None => Ok(&mut field.intercept),
            Some(axis) => field
                .coefficients
                .get_mut(axis)
                .ok_or_else(|| "unknown fitted feature axis".into()),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub initial: Model,
    pub data: Vec<Sequence>,
    pub parameters: Vec<RateField>,
    pub propagation: Propagation,
    pub maximum_intervals: usize,
    pub options: FitOptions,
    /// Ridge on rate parameters (hidden generator and received-mark
    /// intensities, whose survival term identifies their scale). It never
    /// acts on scheduled batch weights; see `scheduled_pseudocount`.
    pub ridge: f64,
    /// Dirichlet pseudo-count alpha per scheduled label and source state:
    /// the objective adds -alpha * sum_e ln P_e(source) for every source row
    /// with a fitted scheduled weight, i.e. alpha extra observations of every
    /// label. This smooths labels never seen in training away from P = 0.
    #[serde(default)]
    pub scheduled_pseudocount: f64,
}
/// Scheduled batch probabilities at zero features,
///   P_e(i) = sum_j W_e,ij.intercept / sum_e' sum_k W_e',ik.intercept,
/// for one (mode, flow, source) row.
fn scheduled_probabilities(
    model: &Model,
    mode: usize,
    flow: &str,
    source: usize,
) -> Result<Vec<f64>> {
    let law = model
        .modes
        .get(mode)
        .and_then(|m| m.flows.iter().find(|f| f.id == flow))
        .and_then(|f| f.scheduled.as_ref())
        .ok_or("fitted flow has no scheduled law")?;
    let mass = law
        .observations
        .iter()
        .map(|m| {
            m.kernel
                .get(source)
                .map(|row| row.iter().map(|a| a.intercept).sum::<f64>())
                .ok_or_else(|| "unknown scheduled source state".to_string())
        })
        .collect::<Result<Vec<f64>>>()?;
    let total: f64 = mass.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return Err("scheduled row has no batch mass".into());
    }
    Ok(mass.iter().map(|m| m / total).collect())
}
/// The (mode, flow, source) scheduled rows with a fitted weight.
///
/// A scheduled row enters the likelihood only through
/// P_e(i) = W_e,i / sum_e' W_e',i, which is invariant to scaling the row.
/// If every intercept of a row is free that scale is not identified (and a
/// ridge would slide it to zero without changing P), so one reference
/// weight per row must stay fixed; such a row is refused.
pub(crate) fn scheduled_rows(
    initial: &Model,
    parameters: &[RateField],
) -> Result<BTreeSet<(usize, String, usize)>> {
    let mut rows = BTreeSet::new();
    for p in parameters {
        if let Transition::Scheduled { source, .. } = &p.transition {
            rows.insert((p.mode, p.flow.clone(), *source));
        }
    }
    for (mode, flow, source) in &rows {
        let law = initial
            .modes
            .get(*mode)
            .and_then(|m| m.flows.iter().find(|f| &f.id == flow))
            .and_then(|f| f.scheduled.as_ref())
            .ok_or("fitted flow has no scheduled law")?;
        let all_free = law.observations.iter().all(|m| {
            (0..m.kernel.get(*source).map_or(0, Vec::len)).all(|destination| {
                parameters.iter().any(|p| {
                    p.mode == *mode
                        && &p.flow == flow
                        && p.coefficient.is_none()
                        && p.transition
                            == Transition::Scheduled {
                                label: m.label.clone(),
                                source: *source,
                                destination,
                            }
                })
            })
        });
        if all_free {
            return Err(
                "scheduled row scale is not identified: keep one reference weight fixed".into(),
            );
        }
    }
    Ok(rows)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fitted {
    pub model: Model,
    pub fit: Fit,
    pub training_score: Score,
}
pub fn fit(request: &Request) -> Result<Fitted> {
    if request.parameters.is_empty()
        || request
            .parameters
            .iter()
            .map(|p| (p.mode, &p.flow, &p.transition, p.coefficient))
            .collect::<BTreeSet<_>>()
            .len()
            != request.parameters.len()
        || !request.ridge.is_finite()
        || request.ridge < 0.
        || !request.scheduled_pseudocount.is_finite()
        || request.scheduled_pseudocount < 0.
    {
        return Err("invalid observed fitting parameters or regularizer".into());
    }
    let rows = scheduled_rows(&request.initial, &request.parameters)?;
    score(
        &request.initial,
        &request.data,
        &request.propagation,
        request.maximum_intervals,
    )?;
    let mut template = request.initial.clone();
    let start = request
        .parameters
        .iter()
        .map(|p| {
            let value = *p.field(&mut template)?;
            if !value.is_finite() || (p.constraint == Constraint::Nonnegative && value < 0.0) {
                return Err("invalid initial local rate parameter".into());
            }
            Ok(if p.constraint == Constraint::Nonnegative {
                value.sqrt()
            } else {
                value
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decode = |values: &[f64]| -> Result<Model> {
        let mut model = request.initial.clone();
        for (p, v) in request.parameters.iter().zip(values) {
            let rate = if p.constraint == Constraint::Nonnegative {
                v * v
            } else {
                *v
            };
            if !rate.is_finite() {
                return Err("local rate overflow".into());
            }
            *p.field(&mut model)? = rate;
        }
        model.validate()?;
        Ok(model)
    };
    let fit = minimize(&start, &request.options, |values| {
        let model = decode(values)?;
        let likelihood = score(
            &model,
            &request.data,
            &request.propagation,
            request.maximum_intervals,
        )?
        .log_likelihood;
        let mut prior = 0.0;
        if request.scheduled_pseudocount > 0.0 {
            for (mode, flow, source) in &rows {
                for p in scheduled_probabilities(&model, *mode, flow, *source)? {
                    if p <= 0.0 {
                        return Err("smoothed scheduled label has zero probability".into());
                    }
                    prior -= request.scheduled_pseudocount * p.ln();
                }
            }
        }
        Ok(-likelihood
            + prior
            + request.ridge
                * request
                    .parameters
                    .iter()
                    .zip(values)
                    .filter(|(p, _)| !matches!(p.transition, Transition::Scheduled { .. }))
                    .map(|(p, v)| {
                        if p.constraint == Constraint::Nonnegative {
                            v.powi(4)
                        } else {
                            v.powi(2)
                        }
                    })
                    .sum::<f64>())
    })?;
    let model = decode(&fit.parameters)?;
    let training_score = score(
        &model,
        &request.data,
        &request.propagation,
        request.maximum_intervals,
    )?;
    Ok(Fitted {
        model,
        fit,
        training_score,
    })
}

#[cfg(test)]
mod observation_contract_tests {
    use super::*;

    fn receipt(receive_ns: u64) -> ReceiptEvidence {
        ReceiptEvidence {
            run_id: "schema-check".into(),
            source: "fixed-contract".into(),
            epoch: 1,
            sequence: receive_ns + 1,
            receive_ns,
            applied_ns: receive_ns,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_sha256: "a".repeat(64),
            public: None,
            public_coverage: Default::default(),
            causal_gap: None,
            training_exclusion: None,
            feature_received: vec![],
            canonical_price_decimals: 0,
            canonical_quantity_decimals: 0,
            canonical_money_decimals: 0,
            encoding: SourceEncoding::CanonicalOnly {
                reason: "fixed schema input, no exchange payload".into(),
            },
            clock_offset_ms: None,
        }
    }
    fn sequence() -> Sequence {
        Sequence {
            prior_time: 0.0,
            initial_snapshot: InitialSnapshot {
                sampled_ns: 0,
                canonical_values: vec![],
                sources: vec![],
            },
            initial_receipt: receipt(0),
            initial: State {
                mode: 0,
                coordinates: vec![],
            },
            start: 0.0,
            received: vec![Received {
                receipt: receipt(1_000_000_000),
                end: 1.0,
                flow: "fixed-contract".into(),
                label: None,
                features: vec![],
            }],
            observation: vec![],
            initial_features: vec![],
        }
    }
    #[test]
    fn current_observation_fields_are_required_even_when_empty() {
        let value = serde_json::to_value(sequence()).unwrap();
        assert!(serde_json::from_value::<Sequence>(value.clone()).is_ok());
        for field in [
            "observation",
            "initial_features",
            "initial_receipt",
            "initial_snapshot",
            "prior_time",
        ] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Sequence>(missing).is_err());
        }
        let mut missing = value;
        missing["received"][0]
            .as_object_mut()
            .unwrap()
            .remove("features");
        assert!(serde_json::from_value::<Sequence>(missing).is_err());
    }
    #[test]
    fn zero_features_are_explicit_and_partial_observations_cannot_bypass_dimensions() {
        let mut sequence = sequence();
        sequence.validate_feature_dimension(0).unwrap();
        assert!(sequence.validate_feature_dimension(1).is_err());
        sequence.observation = vec![FeatureObservation::Conditioned];
        sequence.initial_features = vec![None];
        assert!(sequence.validate_feature_dimension(1).is_err());
        sequence.received[0].features = vec![None];
        sequence.initial_receipt.feature_received = vec![false];
        sequence.received[0].receipt.feature_received = vec![false];
        sequence.initial_snapshot.canonical_values = vec![None];
        sequence.initial_snapshot.sources = vec![vec![]];
        sequence.validate_feature_dimension(1).unwrap();
        sequence.received[0].features[0] = Some(f64::NAN);
        assert!(sequence.validate_feature_dimension(1).is_err());
        sequence.received[0].features[0] = Some(0.0);
        sequence.observation = vec![FeatureObservation::Predicted { tolerance: -1.0 }];
        assert!(sequence.validate_feature_dimension(1).is_err());
    }
}
