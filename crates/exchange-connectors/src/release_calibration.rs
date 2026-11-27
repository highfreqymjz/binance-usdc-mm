//! Fitted model plus deployment parameters → a `ReleaseBuild` (audit A3).
//!
//! Input: an exported [`Dataset`] (its file's sha256 identifies it) and a
//! [`Plan`]: the release template (program structure, support, labels,
//! error inputs, recovery: the deployment parameters) and which of its
//! parameters to fit. The tool runs the fitting entries of
//! `mm_core::joint::fitting` on the dataset, writes the fitted values into
//! the program, generates `calibration_version` from the dataset, plan and
//! report hashes, sets `prior_evidence_hash` to the dataset hash, and emits
//! the build request `build-release` takes, with a report of every fit
//! (held-out likelihood, calibration, and which parameters had no data).
//! Template action evidence summaries are discarded and recomputed from
//! causal own-order records. A diagnostic score never grants action authority;
//! a live decision additionally needs a complete model-bound certificate.
//!
//! The dataset must have been exported under the template's own
//! observation contract (features, rules, schema, labels, support): a
//! mismatch is refused, since the records would then not be what the
//! released model reads.
use crate::Result;
use crate::training_export::{Annotation, Dataset};
use mm_core::{
    contracts::ReleaseBuild,
    joint::{
        belief_qvi::{Affine, Nonlinear},
        compile::Program as JointProgram,
        fitting::{
            self, DiffusionFit, DiffusionRequest, EventWindow, HawkesFit, HawkesRequest,
            LatencyFit, LatencyRequest, MeanRevertingFit, ProgramFit, ProgramFitRequest,
        },
        hawkes::{EventKind, Parameters},
        latency::{Hazard, Sample},
        numeric::FitOptions,
        observed_training::RateField,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffusionTarget {
    /// Index into the bound features.
    pub feature: usize,
    /// (mode, flow) whose drift/variance on the feature's axis receive the
    /// fit; empty: report only.
    #[serde(default)]
    pub apply_to: Vec<(usize, String)>,
}
/// Fits a feature's mean-reverting dynamics and applies the OU drift and
/// variance to declared flows. `sampling_seconds` is the fit's explicit
/// observation scale; an empty `apply_to` records a fit without changing the
/// release template.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeanRevertingTarget {
    pub feature: usize,
    pub sampling_seconds: f64,
    #[serde(default)]
    pub apply_to: Vec<(usize, String)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HawkesChannelPlan {
    pub kind: EventKind,
    /// Public trades of this aggressor side (1 buy, -1 sell) are its events.
    pub aggressor_side: i8,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HawkesPlan {
    /// Index identifying a shared memory/intensity law. Every attachment and
    /// HawkesMark using its axes and old parameters receives the same fit.
    pub memory: usize,
    pub channels: Vec<HawkesChannelPlan>,
    pub mark_edges: Vec<i64>,
    pub cap_multiple: f64,
    pub options: FitOptions,
    /// Execution latency in seconds of the deployment: the fitted decay is
    /// capped at 1 / max(timestamp resolution, latency).
    pub execution_latency_seconds: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyPlan {
    /// Stable id of one or more `Nonlinear::Hazard` execution edges in the
    /// release template. A fitted hazard is written into every matching edge.
    pub name: String,
    pub prior: Hazard,
    /// Own-order delay samples. A public recording has none.
    #[serde(default)]
    pub samples: Vec<Sample>,
    pub ridge: f64,
    pub options: FitOptions,
}

fn fit_hazard_affine(value: &mut Affine, id: &str, hazard: &Hazard) -> usize {
    fn nested(term: &mut Nonlinear, id: &str, hazard: &Hazard) -> usize {
        match term {
            Nonlinear::Hazard {
                id: target,
                hazard: value,
                ..
            } if target == id => {
                **value = hazard.clone();
                1
            }
            Nonlinear::Product { left, right } => {
                fit_hazard_affine(left, id, hazard) + fit_hazard_affine(right, id, hazard)
            }
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => {
                fit_hazard_affine(numerator, id, hazard)
                    + fit_hazard_affine(denominator, id, hazard)
            }
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                fit_hazard_affine(field, id, hazard)
            }
            Nonlinear::HawkesMark { features, .. } => features
                .iter_mut()
                .map(|feature| fit_hazard_affine(feature, id, hazard))
                .sum(),
            Nonlinear::Queue { .. } | Nonlinear::Hazard { .. } => 0,
        }
    }
    value
        .nonlinear
        .iter_mut()
        .map(|term| nested(term, id, hazard))
        .sum()
}

fn fit_hazard_program(program: &mut JointProgram, id: &str, hazard: &Hazard) -> usize {
    fn one(value: &mut Affine, id: &str, hazard: &Hazard) -> usize {
        fit_hazard_affine(value, id, hazard)
    }
    fn many(values: &mut [Affine], id: &str, hazard: &Hazard) -> usize {
        values.iter_mut().map(|v| one(v, id, hazard)).sum()
    }
    fn matrix(values: &mut [Vec<Affine>], id: &str, hazard: &Hazard) -> usize {
        values.iter_mut().map(|row| many(row, id, hazard)).sum()
    }
    let mut found = 0;
    for mode in &mut program.modes {
        found += many(&mut mode.terminal, id, hazard);
        if let Some(boundary) = &mut mode.resolved_boundary {
            found += many(boundary, id, hazard);
        }
        for flow in &mut mode.flows {
            found += matrix(&mut flow.hidden_rates, id, hazard);
            found += matrix(&mut flow.hidden_wealth, id, hazard);
            found += many(&mut flow.drift, id, hazard);
            found += many(&mut flow.variance, id, hazard);
            found += many(&mut flow.wealth_rate, id, hazard);
            for observation in flow.observations.iter_mut().chain(
                flow.scheduled
                    .iter_mut()
                    .flat_map(|law| &mut law.observations),
            ) {
                found += matrix(&mut observation.kernel, id, hazard);
                found += matrix(&mut observation.wealth, id, hazard);
            }
        }
        for intervention in &mut mode.interventions {
            found += one(&mut intervention.wealth, id, hazard);
        }
    }
    for budget in &mut program.risk_budgets {
        for rows in &mut budget.terminal_loss {
            for value in rows {
                found += one(value, id, hazard);
            }
        }
    }
    found
}

/// Replace one identified law everywhere it is consumed. Matching dimensions
/// are insufficient: two hypotheses with different beta/g require distinct H.
fn refit_hawkes_affine(
    value: &mut Affine,
    axes: &[Vec<usize>],
    previous: &str,
    fitted: &Parameters,
) -> Result<usize> {
    use mm_core::joint::controller::fingerprint;
    let mut found = 0;
    for term in &mut value.nonlinear {
        match term {
            Nonlinear::Product { left, right } => {
                found += refit_hawkes_affine(left, axes, previous, fitted)?;
                found += refit_hawkes_affine(right, axes, previous, fitted)?;
            }
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => {
                found += refit_hawkes_affine(numerator, axes, previous, fitted)?;
                found += refit_hawkes_affine(denominator, axes, previous, fitted)?;
            }
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                found += refit_hawkes_affine(field, axes, previous, fitted)?;
            }
            Nonlinear::HawkesMark {
                parameters,
                memory_axes,
                features,
                ..
            } => {
                if memory_axes
                    .iter()
                    .flatten()
                    .any(|a| axes.iter().flatten().any(|b| a == b))
                {
                    if memory_axes.as_slice() != axes
                        || fingerprint(&**parameters)? != previous
                    {
                        return Err("Hawkes refit overlaps a different intensity/memory law".into());
                    }
                    **parameters = fitted.clone();
                    found += 1;
                }
                for feature in features {
                    found += refit_hawkes_affine(feature, axes, previous, fitted)?;
                }
            }
            Nonlinear::Hazard { features, .. } => {
                for feature in features {
                    found += refit_hawkes_affine(feature, axes, previous, fitted)?;
                }
            }
            Nonlinear::Queue { .. } => {}
        }
    }
    Ok(found)
}

fn refit_hawkes_program(
    program: &mut JointProgram,
    memory: usize,
    fitted: &Parameters,
    quantities: &[MarkQuantity],
) -> Result<()> {
    use mm_core::joint::controller::fingerprint;
    fitted.validate(0.0, 10_000)?;
    let target = program
        .memory
        .get(memory)
        .ok_or("Hawkes memory attachment absent")?;
    let axes = target.axes.clone();
    let previous = fingerprint(&target.parameters)?;
    let basis_hash = |p: &Parameters| {
        fingerprint(&(
            &p.beta,
            p.channels
                .iter()
                .map(|c| (c.kind, c.mark_scale))
                .collect::<Vec<_>>(),
        ))
    };
    let old_basis = basis_hash(&target.parameters)?;
    if axes.len() != fitted.channels.len()
        || axes.iter().any(|a| a.len() != fitted.beta.len())
        || target
            .parameters
            .channels
            .iter()
            .zip(&fitted.channels)
            .any(|(old, new)| old.kind != new.kind || old.weights.len() != new.weights.len())
    {
        return Err("memory attachment axes do not match the fitted Hawkes law".into());
    }
    // The caller receives no partially updated model on a conflicting template.
    let mut next = program.clone();
    let fitted_shared = mm_core::joint::shared::Shared::new(fitted.clone());
    for attachment in &mut next.memory {
        if attachment
            .axes
            .iter()
            .flatten()
            .any(|a| axes.iter().flatten().any(|b| a == b))
        {
            if attachment.axes != axes || fingerprint(&attachment.parameters)? != previous {
                return Err("Hawkes refit overlaps a different memory attachment".into());
            }
            attachment.parameters = fitted_shared.clone();
            for (label, _, mark) in &mut attachment.received_marks {
                if let Some(q) = quantities
                    .iter()
                    .find(|q| q.label == *label && q.status != fitting::NO_DATA)
                {
                    mark.quantity = q.quantity;
                }
            }
        }
    }
    let replace = |value: &mut Affine| refit_hawkes_affine(value, &axes, &previous, fitted);
    let mut found = 0;
    for mode in &mut next.modes {
        for value in mode
            .terminal
            .iter_mut()
            .chain(mode.resolved_boundary.iter_mut().flatten())
            .chain(mode.interventions.iter_mut().map(|i| &mut i.wealth))
        {
            found += replace(value)?;
        }
        for flow in &mut mode.flows {
            for value in flow
                .hidden_rates
                .iter_mut()
                .chain(&mut flow.hidden_wealth)
                .flatten()
                .chain(&mut flow.drift)
                .chain(&mut flow.variance)
                .chain(&mut flow.wealth_rate)
                .chain(flow.factors.iter_mut().map(|f| &mut f.variance))
            {
                found += replace(value)?;
            }
            for observation in flow
                .observations
                .iter_mut()
                .chain(flow.scheduled.iter_mut().flat_map(|s| &mut s.observations))
            {
                // A matrix without a nonlinear term holds no Hawkes law; a
                // write through a shared matrix would copy it for nothing.
                let linear = |m: &[Vec<Affine>]| m.iter().flatten().all(|a| a.nonlinear.is_empty());
                if !linear(&observation.kernel) {
                    for value in observation.kernel.iter_mut().flatten() {
                        found += replace(value)?;
                    }
                }
                if !linear(&observation.wealth) {
                    for value in observation.wealth.iter_mut().flatten() {
                        found += replace(value)?;
                    }
                }
            }
        }
    }
    for value in next
        .risk_budgets
        .iter_mut()
        .flat_map(|b| b.terminal_loss.iter_mut().flatten())
    {
        found += replace(value)?;
    }
    for value in next
        .joint_wealth
        .iter_mut()
        .flat_map(|a| a.paths.iter_mut().map(|p| &mut p.weight))
        .chain(
            next.edge_wealth
                .iter_mut()
                .flat_map(|a| a.paths.iter_mut().map(|p| &mut p.weight)),
        )
    {
        found += replace(value)?;
    }
    if found == 0 {
        return Err("fitted Hawkes memory has no matching intensity law".into());
    }
    let flat_axes: Vec<_> = axes.iter().flatten().copied().collect();
    let new_parameter = fingerprint(fitted)?;
    let new_basis = basis_hash(fitted)?;
    for hypothesis in &mut next.hypotheses {
        if hypothesis.memory_axes.iter().any(|a| flat_axes.contains(a)) {
            if hypothesis.memory_axes != flat_axes
                || hypothesis.parameter_sha256 != previous
                || hypothesis.memory_basis_sha256 != old_basis
            {
                return Err(
                    "Hawkes refit cannot identify the joint hypothesis parameter basis".into(),
                );
            }
            hypothesis.parameter_sha256 = new_parameter.clone();
            hypothesis.memory_basis_sha256 = new_basis.clone();
        }
    }
    *program = next;
    Ok(())
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedPlan {
    pub parameters: Vec<RateField>,
    pub options: FitOptions,
    pub ridge: f64,
    pub maximum_intervals: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// A hand-assembled release structure whose declared parameters are
    /// fitted; exactly one of `template` and `generate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<ReleaseBuild>,
    /// The release generated from the evaluation mandate and the fits
    /// (`release_builder`): no hand-written structure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate: Option<crate::release_builder::Generator>,
    pub holdout_fraction: f64,
    /// Real own-order evidence qualification. Public training data can fit
    /// market dynamics but can never satisfy this plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification: Option<crate::action_evidence::QualificationPlan>,
    /// Explicit support and transfer contracts for held-out wealth comparisons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paired_qualification: Vec<crate::action_evidence::paired_calibration::Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_source_wal: Option<crate::action_evidence::paired_calibration::WalCut>,
    #[serde(default)]
    pub diffusion: Vec<DiffusionTarget>,
    #[serde(default)]
    pub mean_reverting: Vec<MeanRevertingTarget>,
    #[serde(default)]
    pub hawkes: Option<HawkesPlan>,
    #[serde(default)]
    pub latency: Vec<LatencyPlan>,
    /// Dense diagnostic rate fitting only; never qualifies a Joint program.
    #[serde(default)]
    pub observed: Option<ObservedPlan>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkQuantity {
    pub label: String,
    pub status: String,
    pub records: u64,
    /// Mean traded lots of the label's records on the channel's side: the
    /// excitation mark written into the program.
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    /// Exact origin of split_time and every reported model timestamp.
    pub time_origin_ns: u64,
    pub dataset_sha256: String,
    pub plan_sha256: String,
    pub calibration_version: String,
    /// Model time (s) of the one train/held-out split every fit used.
    #[serde(default)]
    pub split_time: Option<f64>,
    pub diffusion: Vec<(usize, DiffusionFit)>,
    /// Diffusion of the official mark (ticks): the common factor of every
    /// live own order's edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_diffusion: Option<DiffusionFit>,
    #[serde(default)]
    pub mean_reverting: Vec<(usize, MeanRevertingFit)>,
    pub hawkes: Option<HawkesFit>,
    /// Physical-time (exchange event clock) Hawkes fit of a generated joint
    /// release whose mandate left `physical_hawkes` null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_hawkes: Option<HawkesFit>,
    /// The released physical-time Hawkes law was supplied by the mandate,
    /// not fitted by this calibration: it has no held-out score here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub physical_hawkes_supplied: bool,
    /// Public trade delivery delay with its clock-offset enclosure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_delivery_seconds: Option<PublicDelivery>,
    pub hawkes_marks: Vec<MarkQuantity>,
    pub latency: Vec<(String, LatencyFit)>,
    pub observed: Option<ProgramFitSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_evidence_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_scores: Vec<crate::action_evidence::Score>,
    /// Every parameter kept at the template value for lack of data.
    pub no_data: Vec<String>,
    pub caveats: Vec<String>,
}
/// Final report produced by both generated and template release calibration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationReport {
    #[serde(flatten)]
    pub fit: Report,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2_evidence: Option<crate::action_evidence::coverage::Report>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paired_wealth_coverage: Vec<crate::action_evidence::paired_coverage::Group>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paired_qualification: Vec<mm_core::joint::qvi_runtime::ActionEvidenceSummary>,
}
impl std::ops::Deref for CalibrationReport {
    type Target = Report;
    fn deref(&self) -> &Report {
        &self.fit
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ObservedScoreContract {
    DenseDiagnostic,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramFitSummary {
    /// Required on the wire so an old unlabelled score cannot claim the
    /// current scoring contract. No variant grants Joint market authority.
    pub score_contract: ObservedScoreContract,
    pub status: String,
    pub train_records: usize,
    pub holdout_records: usize,
    pub train_log_likelihood: f64,
    pub holdout_log_likelihood: Option<f64>,
    pub holdout_template_log_likelihood: Option<f64>,
    pub holdout_labels: BTreeMap<String, fitting::LabelCount>,
    pub converged: Option<bool>,
    pub parameters: Vec<f64>,
}
impl From<&ProgramFit> for ProgramFitSummary {
    fn from(f: &ProgramFit) -> Self {
        Self {
            score_contract: ObservedScoreContract::DenseDiagnostic,
            status: f.status.clone(),
            train_records: f.train_records,
            holdout_records: f.holdout_records,
            train_log_likelihood: f.train_log_likelihood,
            holdout_log_likelihood: f.holdout_log_likelihood,
            holdout_template_log_likelihood: f.holdout_template_log_likelihood,
            holdout_labels: f.holdout_labels.clone(),
            converged: f.fit.as_ref().map(|f| f.converged),
            parameters: f
                .fit
                .as_ref()
                .map(|f| f.parameters.clone())
                .unwrap_or_default(),
        }
    }
}

/// The dataset's observation contract must be the template's.
fn check_contract(plan: &Plan, dataset: &Dataset) -> Result<()> {
    let t = plan
        .template
        .as_ref()
        .ok_or("calibration plan has no template")?;
    let s = &dataset.spec;
    let same = |a: &dyn crate::Json, b: &dyn crate::Json| a.json() == b.json();
    if t.program.time_origin_ns != s.time_origin_ns
        || !same(&t.program.binding.features, &s.features)
        || !same(&t.program.binding.observation, &s.observation)
        || !same(&t.observation_schema, &s.schema)
        || !same(&Some(t.batch_labels.clone()), &s.batch_labels)
        || !same(&t.support, &s.support)
        || t.initial_flow != s.initial_flow
        || t.maximum_market_age_ns != s.maximum_market_age_ns
    {
        return Err(
            "dataset was exported under another observation contract than the release template"
                .into(),
        );
    }
    Ok(())
}

/// Reject old absolute float epochs and invalid relative spans; input times
/// are never repaired by subtracting an origin after precision has been lost.
pub(crate) fn validate_dataset_clock(dataset: &Dataset) -> Result<()> {
    dataset.validate()?;
    check_dataset_clock(dataset)
}
/// The clock part of `validate_dataset_clock`, for a dataset its assembler
/// has just validated.
fn check_dataset_clock(dataset: &Dataset) -> Result<()> {
    use mm_core::joint::belief_qvi::model_instant_ns;
    for sequence in &dataset.sequences {
        let mut previous = model_instant_ns(dataset.spec.time_origin_ns, sequence.start)?;
        for record in sequence.received.iter() {
            let current = model_instant_ns(dataset.spec.time_origin_ns, record.end)?;
            if current < previous {
                return Err("dataset receipt precedes prior integer timestamp".into());
            }
            previous = current;
        }
    }
    Ok(())
}

/// Infer the source clock grid from exact absolute receipt timestamps.
/// Relative model coordinates must be inverted first so an arbitrary release
/// origin cannot change the grid and thereby change the Hawkes decay cap.
/// This observed grid is only a sampling precision estimate; it does not
/// establish the source clock precision or any statistical qualification.
fn timestamp_resolution_ns(times: &[u64]) -> Result<f64> {
    if times.is_empty() {
        return Err("cannot infer timestamp resolution from an empty dataset".into());
    }
    let divisor = times.iter().copied().fold(0_u64, |mut a, mut b| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    });
    Ok(divisor.max(1) as f64 / 1_000_000_000.0)
}

/// The Hawkes fit request for the dataset: its Hawkes events, the source
/// timestamp resolution recovered from exact absolute integer sequence starts
/// and record ends, and the plan's execution latency together set the decay
/// cap to 1 / max(resolution, latency).
pub fn hawkes_request(
    h: &HawkesPlan,
    dataset: &Dataset,
    holdout_fraction: f64,
) -> Result<HawkesRequest> {
    let times: Vec<u64> = dataset
        .sequences
        .iter()
        .flat_map(|s| std::iter::once(s.start).chain(s.received.iter().map(|r| r.end)))
        .map(|time| mm_core::joint::belief_qvi::model_instant_ns(dataset.spec.time_origin_ns, time))
        .collect::<Result<_>>()?;
    hawkes_base(h, hawkes_windows(dataset, &h.channels), &times, holdout_fraction)
}
/// The request of a plan over `windows`, with the timestamp resolution of
/// the exact integer sequence starts and record ends `times` (ns).
pub fn hawkes_base(
    h: &HawkesPlan,
    windows: Vec<EventWindow>,
    times: &[u64],
    holdout_fraction: f64,
) -> Result<HawkesRequest> {
    Ok(HawkesRequest {
        kinds: h.channels.iter().map(|c| c.kind).collect(),
        windows,
        mark_edges: h.mark_edges.clone(),
        cap_multiple: h.cap_multiple,
        holdout_fraction,
        options: h.options.clone(),
        split_time: None,
        time_resolution: timestamp_resolution_ns(times)?,
        covariates: 0,
        execution_latency: h.execution_latency_seconds,
    })
}
/// Hawkes events from the dataset: public trades by aggressor side, at the
/// record's receive time, with their summed lots as the mark. A record's
/// events before its start are unknown (each sequence starts after a break
/// or at the recording start), so windows carry no warm-up and start from
/// rest.
fn hawkes_windows(dataset: &Dataset, channels: &[HawkesChannelPlan]) -> Vec<EventWindow> {
    dataset
        .sequences
        .iter()
        .zip(&dataset.annotations)
        .filter_map(|(s, notes)| {
            let end = s.received.last()?.end;
            let mut events = Vec::new();
            for (r, n) in s.received.iter().zip(notes.iter()) {
                let Some(content) = &n.content else { continue };
                for (c, plan) in channels.iter().enumerate() {
                    let side = if plan.aggressor_side > 0 { 0 } else { 1 };
                    if let Some(t) = &content.trades[side] {
                        events.push((r.end, c, t.lots));
                    }
                }
            }
            Some(EventWindow {
                start: s.start,
                end,
                events,
                warmup: Vec::new(),
                covariates: Vec::new(),
            })
        })
        .collect()
}
/// Mean actual lots of the records of each received-mark label, on the
/// side of its channel (audit A5: excitation by the observed mark, not a
/// compile-time constant). Only records ending at or before `until` count
/// (the calibration's training part: held-out records must not shape the
/// model they are scored on).
pub fn label_mark_quantities(
    dataset: &Dataset,
    marks: &[(String, usize)],
    channels: &[HawkesChannelPlan],
    until: Option<f64>,
) -> Vec<MarkQuantity> {
    marks
        .iter()
        .map(|(label, channel)| {
            let side = channels
                .get(*channel)
                .map_or(0, |c| if c.aggressor_side > 0 { 0 } else { 1 });
            let mut total = 0i64;
            let mut n = 0u64;
            for (s, notes) in dataset.sequences.iter().zip(&dataset.annotations) {
                for (r, Annotation { content, .. }) in s.received.iter().zip(notes.iter()) {
                    if r.label.as_deref() == Some(label.as_str())
                        && until.is_none_or(|u| r.end <= u)
                        && let Some(t) = content.as_ref().and_then(|c| c.trades[side].as_ref())
                    {
                        total += t.lots;
                        n += 1;
                    }
                }
            }
            MarkQuantity {
                label: label.clone(),
                status: if n == 0 {
                    fitting::NO_DATA
                } else {
                    fitting::FITTED
                }
                .into(),
                records: n,
                quantity: if n == 0 {
                    0
                } else {
                    ((total as f64 / n as f64).round() as i64).max(1)
                },
            }
        })
        .collect()
}

/// The calibration's time split: the `holdout_fraction` quantile of every
/// record's end time over all sequences (`None` without records).
pub fn split_time(dataset: &Dataset, holdout_fraction: f64) -> Result<Option<f64>> {
    split_of(
        dataset
            .sequences
            .iter()
            .flat_map(|s| s.received.iter().map(|r| r.end))
            .collect(),
        holdout_fraction,
    )
}
/// The `holdout_fraction` quantile of the record end times `times`.
pub fn split_of(mut times: Vec<f64>, holdout_fraction: f64) -> Result<Option<f64>> {
    if !(holdout_fraction > 0.0 && holdout_fraction < 1.0) {
        return Err("holdout fraction must be in (0, 1)".into());
    }
    if times.is_empty() {
        return Ok(None);
    }
    times.sort_by(f64::total_cmp);
    let k = ((times.len() as f64) * (1.0 - holdout_fraction)) as usize;
    Ok(Some(times[k.saturating_sub(1)]))
}

fn feature_series(dataset: &Dataset, feature: usize) -> Vec<Vec<(f64, f64)>> {
    dataset
        .sequences
        .iter()
        .map(|s| {
            let mut v = Vec::new();
            if let Some(Some(x)) = s.initial_features.get(feature) {
                v.push((s.start, *x));
            }
            for r in s.received.iter() {
                if let Some(Some(x)) = r.features.get(feature) {
                    v.push((r.end, *x));
                }
            }
            v
        })
        .collect()
}

/// Scores causal own-order evidence and attaches diagnostic summaries only.
/// Empirical predictive scores do not certify joint economic action values.
/// Returns the actual evidence hash and component scores for the report.
enum ActionEvidence<'a> {
    Encoded(&'a [u8]),
    Prepared(&'a crate::action_evidence::Dataset),
}

fn summarize_action_evidence(
    plan: &Plan,
    build: &mut ReleaseBuild,
    action_evidence_bytes: Option<ActionEvidence<'_>>,
    caveats: &mut Vec<String>,
) -> Result<(
    Option<String>,
    Vec<crate::action_evidence::Score>,
    Option<crate::action_evidence::coverage::Report>,
    Vec<crate::action_evidence::paired_coverage::Group>,
)> {
    let mut action_evidence_sha256 = None;
    let mut action_scores = Vec::new();
    let mut p2 = None;
    let mut paired_wealth_coverage = Vec::new();
    // Discard inherited summaries; evidence identity alone grants no action.
    build.program.action_evidence_summaries.clear();
    match (&plan.qualification, action_evidence_bytes) {
        (Some(qualification_plan), Some(input)) => {
            let decoded;
            let (evidence, identity) = match input {
                ActionEvidence::Encoded(bytes) => {
                    decoded = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
                    (&decoded, crate::hash(bytes))
                }
                ActionEvidence::Prepared(dataset) => (dataset, serialized_sha256(dataset)?),
            };
            action_evidence_sha256 = Some(identity);
            let (scores, coverage, paired) = crate::action_evidence::score_release(
                evidence,
                plan.holdout_fraction,
                qualification_plan,
            )?;
            let contract_sha256 = mm_core::joint::controller::fingerprint(
                build
                    .program
                    .contract
                    .as_ref()
                    .ok_or("release program lacks its contract identity")?,
            )?;
            if paired.iter().any(|group| group.key.contract_sha256 != contract_sha256) {
                return Err("paired wealth evidence belongs to another contract identity".into());
            }
            if !paired.is_empty() {
                let overlap = paired.iter().filter(|group| {
                    group.counts.observed_candidate > 0 && group.counts.observed_baseline > 0
                }).count();
                caveats.push(format!(
                    "frozen paired wealth coverage: {overlap}/{} exact policy cohorts observed both arms; unresolved or overridden cycles are retained separately",
                    paired.len(),
                ));
                caveats.push(
                    "fixed-T cycle outcomes mature at or after T; live calibration needs identified assignment and validated transport from prior cycles to the current policy and T/g, including the unsampled payoff range"
                        .into(),
                );
            }
            paired_wealth_coverage = paired;
            action_scores = scores;
            if coverage.groups.iter().any(|group| group.key.contract_sha256 != contract_sha256) {
                return Err("own-order evidence belongs to another contract identity".into());
            }
            p2 = Some(coverage);
            if !plan.paired_qualification.is_empty() {
                let contract = build.program.contract.as_ref().ok_or("missing paired contract")?;
                let artifact = build.program.compile()?.artifact;
                let wal = plan.paired_source_wal.as_ref().ok_or("missing paired source WAL")?;
                let replayed = crate::action_evidence::paired_calibration::replay_source(wal, evidence)?;
                build.program.action_evidence_summaries = crate::action_evidence::paired_calibration::qualify(
                    &plan.paired_qualification, qualification_plan, &replayed, &artifact,
                    &contract_sha256, contract.money_decimals,
                )?;
                caveats.push("paired wealth bounds retain every unidentified arm and are conditional on the independently reviewed payoff support and finite-cohort transfer assumptions; they do not certify path risk".into());
            }
            if build.program.action_evidence_summaries.is_empty() {
                caveats.push(
                    "real own-order scores have no durably bound evidence summary; they do not establish joint economic action qualification"
                        .into(),
                );
            }
            caveats.push(
                "same-policy physical path risk through T/g is Unknown for Maker actions without an independently verified suffix"
                    .into(),
            );
        }
        (Some(_), None) => caveats.push(
            "qualification requested without causal own-order evidence; every risk action remains unsupported"
                .into(),
        ),
        (None, Some(_)) => {
            return Err("action evidence supplied without a qualification scoring plan".into())
        }
        (None, None) => {}
    }

    Ok((action_evidence_sha256, action_scores, p2, paired_wealth_coverage))
}
fn calibrate_generated(
    plan: &Plan,
    generator: &crate::release_builder::Generator,
    dataset: &Dataset,
    dataset_sha256: String,
    action_evidence_bytes: Option<ActionEvidence<'_>>,
) -> Result<(ReleaseBuild, CalibrationReport)> {
    // `hawkes` is allowed only as the deployment's execution-latency
    // declaration: `release_builder::calibrate` requires it there and
    // fits the generated Hawkes with its own fixed channels/marks/options
    // (rejecting it here made every generated calibration fail).
    if plan.template.is_some()
        || !plan.diffusion.is_empty()
        || !plan.mean_reverting.is_empty()
        || !plan.latency.is_empty()
        || plan.observed.is_some()
    {
        return Err("a generated calibration plan declares no template or fit targets".into());
    }
    let (mut build, mut report, report_sha256) =
        crate::release_builder::calibrate(plan, generator, dataset, dataset_sha256)?;
    // Generated and template builds use the same replay and paired
    // calibration. Component scores alone cannot qualify an action.
    let mut caveats = std::mem::take(&mut report.caveats);
    let (evidence_sha, scores, p2_evidence, paired_wealth_coverage) =
        summarize_action_evidence(plan, &mut build, action_evidence_bytes, &mut caveats)?;
    report.caveats = caveats;
    report.action_evidence_sha256 = evidence_sha;
    report.action_scores = scores;
    let mut report = CalibrationReport {
        fit: report,
        p2_evidence,
        paired_wealth_coverage,
        paired_qualification: build.program.action_evidence_summaries.clone(),
    };
    let report_sha256 = if report.action_evidence_sha256.is_some() || plan.qualification.is_some() {
        report.fit.calibration_version.clear();
        let digest = crate::hash(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
        report.fit.calibration_version = format!(
            "builder-v17:dataset={}:plan={}:report={}",
            &report.fit.dataset_sha256[..16],
            &report.fit.plan_sha256[..16],
            &digest[..16],
        );
        build.program.calibration_version = report.fit.calibration_version.clone();
        if let Some(support) = &mut build.program.action_support {
            support.evidence_sha256 = mm_core::joint::controller::fingerprint(
                &build.program.calibration_version.as_str(),
            )?;
        }
        digest
    } else {
        report_sha256
    };
    let source_sha256 =
        crate::hash(&serde_json::to_vec(&dataset.inputs).map_err(|e| e.to_string())?);
    build.qualifications = qualifications(
        &report,
        &report_sha256,
        &source_sha256,
        holdout_span(dataset, report.split_time)?,
    )?;
    Ok((build, report))
}

/// Checks the clock of a dataset the service's window has just assembled
/// and validated (`Assembler::snapshot`, the window's merge) and returns the
/// SHA-256 of its normal JSON encoding, computed without holding that
/// encoding. This is the identity
/// `calibrate_prepared_window` is then given.
pub(crate) fn prepare_live_window(dataset: &Dataset) -> Result<String> {
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    check_dataset_clock(dataset)?;
    serialized_sha256(dataset)
}

fn serialized_sha256(dataset: &impl serde::Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = std::io::BufWriter::with_capacity(1 << 16, HashWriter(Sha256::new()));
    serde_json::to_writer(&mut writer, dataset).map_err(|e| e.to_string())?;
    let writer = writer.into_inner().map_err(|e| e.to_string())?;
    Ok(format!("{:x}", writer.0.finalize()))
}

/// Generated calibration of a live window that `prepare_live_window` has
/// checked and identified where it was assembled. The dataset may come
/// without its retained wire payloads (no fit reads them; they belong to
/// the identity already taken), so it is not validated again here.
pub(crate) fn calibrate_prepared_window(
    plan: &Plan,
    dataset: &Dataset,
    dataset_sha256: String,
    evidence: Option<&crate::action_evidence::Dataset>,
) -> Result<(ReleaseBuild, CalibrationReport)> {
    if dataset.format != crate::training_export::FORMAT
        || !plan.paired_qualification.is_empty()
        || dataset_sha256.len() != 64
        || !dataset_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("expected an identified live-window calibration without paired targets".into());
    }
    let generator = plan.generate.as_ref().ok_or("live-window generator absent")?;
    calibrate_generated(plan, generator, dataset, dataset_sha256, evidence.map(ActionEvidence::Prepared))
}

/// Runs the plan on the recorded dataset and returns a ReleaseBuild and report.
pub fn calibrate(
    plan: &Plan,
    dataset_bytes: &[u8],
    action_evidence_bytes: Option<&[u8]>,
) -> Result<(ReleaseBuild, CalibrationReport)> {
    if !plan.paired_qualification.is_empty()
        && (plan.qualification.is_none() || action_evidence_bytes.is_none() || plan.paired_source_wal.is_none())
    {
        return Err("paired calibration requires the own-order plan, evidence export and original WAL cut".into());
    }
    if plan.observed.is_some()
        && plan.template.as_ref().is_some_and(|build| {
            build.program.joint.is_some() || build.program.joint_seed.is_some()
        })
    {
        return Err(
            "Joint calibration cannot use Dense observed-program diagnostics as market qualification"
                .into(),
        );
    }
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    validate_dataset_clock(&dataset)?;
    if let Some(generator) = &plan.generate {
        return calibrate_generated(
            plan, generator, &dataset, crate::hash(dataset_bytes), action_evidence_bytes.map(ActionEvidence::Encoded),
        );
    }
    check_contract(plan, &dataset)?;
    let mut latency_ids = std::collections::BTreeSet::new();
    for target in &plan.latency {
        if target.name.is_empty() || !latency_ids.insert(target.name.as_str()) {
            return Err("latency calibration ids must be non-empty and unique".into());
        }
    }
    let dataset_sha256 = crate::hash(dataset_bytes);
    let plan_sha256 = crate::hash(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
    let mut build = plan
        .template
        .clone()
        .ok_or("calibration plan has neither a template nor a generator")?;
    // Qualifications must come from scored causal WAL evidence.
    build.program.action_evidence_summaries.clear();
    let offset = build.program.hidden_states - 1;
    // One time split for every fit and every statistic of this
    // calibration: records ending at or before it train, the rest are held
    // out (audit review D: no fit or mark quantity reads held-out records,
    // and all fits hold out the same span).
    let split_time = split_time(&dataset, plan.holdout_fraction)?;
    let mut no_data = Vec::new();
    let mut caveats = vec![
        "fitted on a replayed public recording; not verified against a live venue".to_string(),
        "public data holds no own-order fills, queue outcomes or delays and cannot create action qualification".to_string(),
    ];

    let mut diffusion = Vec::new();
    for target in &plan.diffusion {
        let fit = fitting::fit_diffusion(&DiffusionRequest {
            series: feature_series(&dataset, target.feature),
            holdout_fraction: plan.holdout_fraction,
            split_time,
        })?;
        if fit.status == fitting::NO_DATA {
            no_data.push(format!("diffusion of feature {}", target.feature));
        } else {
            for (mode, flow) in &target.apply_to {
                let f = build
                    .program
                    .modes
                    .get_mut(*mode)
                    .and_then(|m| m.flows.iter_mut().find(|f| &f.id == flow))
                    .ok_or("diffusion target flow absent")?;
                let axis = offset + target.feature;
                f.drift
                    .get_mut(axis)
                    .ok_or("diffusion axis absent")?
                    .intercept = fit.drift;
                f.variance
                    .get_mut(axis)
                    .ok_or("diffusion axis absent")?
                    .intercept = fit.variance;
            }
        }
        diffusion.push((target.feature, fit));
    }

    let mut mean_reverting = Vec::new();
    for target in &plan.mean_reverting {
        if !(target.sampling_seconds.is_finite() && target.sampling_seconds > 0.0) {
            return Err(format!(
                "invalid mean-reverting sampling_seconds for feature {}",
                target.feature
            ));
        }
        let fit = fitting::fit_mean_reverting_sampled(
            &DiffusionRequest {
                series: feature_series(&dataset, target.feature),
                holdout_fraction: plan.holdout_fraction,
                split_time,
            },
            target.sampling_seconds,
        )?;
        if fit.status == fitting::NO_DATA {
            no_data.push(format!(
                "mean-reverting dynamics of feature {}",
                target.feature
            ));
        } else {
            for (mode, flow) in &target.apply_to {
                let f = build
                    .program
                    .modes
                    .get_mut(*mode)
                    .and_then(|m| m.flows.iter_mut().find(|f| &f.id == flow))
                    .ok_or("mean-reverting target flow absent")?;
                let axis = offset + target.feature;
                let drift = f
                    .drift
                    .get_mut(axis)
                    .ok_or("mean-reverting drift axis absent")?;
                drift.intercept = fit.kappa * fit.theta;
                *drift
                    .coefficients
                    .get_mut(axis)
                    .ok_or("mean-reverting coefficient axis absent")? = -fit.kappa;
                f.variance
                    .get_mut(axis)
                    .ok_or("mean-reverting variance axis absent")?
                    .intercept = fit.variance;
            }
        }
        mean_reverting.push((target.feature, fit));
    }

    let (mut hawkes, mut hawkes_marks) = (None, Vec::new());
    if let Some(h) = &plan.hawkes {
        let mut request = hawkes_request(h, &dataset, plan.holdout_fraction)?;
        request.split_time = split_time;
        let fit = fitting::fit_hawkes(&request)?;
        if let Some(t) = fit.tie_imputation.as_ref().filter(|t| t.tied_records > 0) {
            caveats.push(format!(
                "Hawkes: {} records share timestamps at resolution {} s and were imputed inside their cells; decay bias is unverified at beta*delta = {:.2}",
                t.tied_records,
                t.time_resolution,
                t.beta_times_resolution
            ));
        }
        let attachment = build
            .program
            .memory
            .get(h.memory)
            .ok_or("Hawkes plan names an absent memory attachment")?;
        let mut marks: Vec<(String, usize)> = build
            .program
            .memory
            .iter()
            .filter(|a| a.axes == attachment.axes)
            .flat_map(|a| &a.received_marks)
            .map(|(l, c, _)| (l.clone(), *c))
            .collect();
        marks.sort();
        marks.dedup();
        if marks.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("one Hawkes label maps to multiple excitation channels".into());
        }
        hawkes_marks = label_mark_quantities(&dataset, &marks, &h.channels, split_time);
        for q in &hawkes_marks {
            if q.status == fitting::NO_DATA {
                no_data.push(format!("excitation mark of label {}", q.label));
            }
        }
        match &fit.parameters {
            Some(p) => refit_hawkes_program(&mut build.program, h.memory, p, &hawkes_marks)?,
            None => no_data.push("Hawkes parameters".into()),
        }
        hawkes = Some(fit);
    }

    let mut latency = Vec::new();
    for l in &plan.latency {
        let fit = fitting::fit_latency(&LatencyRequest {
            prior: l.prior.clone(),
            samples: l.samples.clone(),
            ridge: l.ridge,
            holdout_fraction: plan.holdout_fraction,
            options: l.options.clone(),
        })?;
        if fit.status == fitting::NO_DATA {
            no_data.push(format!("delay hazard {}: no data", l.name));
        } else {
            let targets = fit_hazard_program(&mut build.program, &l.name, &fit.hazard);
            if targets == 0 {
                return Err(format!(
                    "fitted delay hazard {} has no matching execution edge in the release template",
                    l.name
                ));
            }
        }
        latency.push((l.name.clone(), fit));
    }

    let mut observed = None;
    if let Some(o) = &plan.observed {
        caveats.push(
            "observed-program scores use the Dense diagnostic state and grant no Joint market qualification"
                .into(),
        );
        let fit = fitting::fit_program(&ProgramFitRequest {
            program: build.program.clone(),
            data: dataset.sequences.clone(),
            parameters: o.parameters.clone(),
            propagation: build.support.propagation(),
            maximum_intervals: o.maximum_intervals,
            options: o.options.clone(),
            ridge: o.ridge,
            holdout_fraction: plan.holdout_fraction,
            split_time,
        })?;
        if fit.status == fitting::NO_DATA {
            no_data.push("observed rate fields".into());
        } else {
            build.program = fit.program.clone();
        }
        observed = Some(ProgramFitSummary::from(&fit));
    }
    if plan.latency.is_empty() {
        caveats.push("no delay hazard was declared for fitting".into());
    }

    let (action_evidence_sha256, action_scores, p2_evidence, paired_wealth_coverage) =
        summarize_action_evidence(plan, &mut build, action_evidence_bytes.map(ActionEvidence::Encoded), &mut caveats)?;

    if !no_data.is_empty() {
        return Err(format!(
            "calibration has requested targets without data; refusing to emit a ReleaseBuild: {}",
            no_data.join(", ")
        ));
    }
    let fit = Report {
        time_origin_ns: dataset.spec.time_origin_ns,
        split_time,
        dataset_sha256: dataset_sha256.clone(),
        plan_sha256,
        calibration_version: String::new(),
        diffusion,
        mark_diffusion: None,
        mean_reverting,
        hawkes,
        physical_hawkes: None,
        physical_hawkes_supplied: false,
        public_delivery_seconds: None,
        hawkes_marks,
        latency,
        observed,
        action_evidence_sha256,
        action_scores,
        no_data,
        caveats,
    };
    let mut report = CalibrationReport {
        fit, p2_evidence, paired_wealth_coverage,
        paired_qualification: build.program.action_evidence_summaries.clone(),
    };
    let report_sha256 = crate::hash(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
    // fit-v5: Dense observed-program diagnostics cannot fit Joint programs
    // or emit a live market component qualification.
    // fit-v4: a fixed origin and exact integer source timestamps determine
    // the observed source grid, independently of relative clock coordinates.
    // fit-v3: the timestamp resolution was the decade times the common
    // divisor of the record times, so a non-decimal clock (4 ms) is no
    // longer read as the finer decade.
    // fit-v2: Hawkes fits cap the decay at 1/max(timestamp resolution,
    // execution latency), impute tied records inside their cells and report
    // it (HawkesPlan.execution_latency_seconds, HawkesFit.tie_imputation).
    // fit-v1 fits had neither.
    report.fit.calibration_version = format!(
        "fit-v5:dataset={}:plan={}:report={}",
        &dataset_sha256[..16],
        &report.plan_sha256[..16],
        &report_sha256[..16]
    );
    build.program.calibration_version = report.calibration_version.clone();
    let source_sha256 =
        crate::hash(&serde_json::to_vec(&dataset.inputs).map_err(|e| e.to_string())?);
    build.qualifications = qualifications(
        &report,
        &report_sha256,
        &source_sha256,
        holdout_span(&dataset, split_time)?,
    )?;
    build.prior_evidence_hash = dataset_sha256;
    Ok((build, report))
}

/// Model time (s) from the train/held-out split to the last record.
fn holdout_span(dataset: &Dataset, split_time: Option<f64>) -> Result<f64> {
    let split = split_time.ok_or("calibration has no train/held-out split")?;
    let last = dataset
        .sequences
        .iter()
        .flat_map(|sequence| sequence.received.iter().map(|r| r.end))
        .fold(f64::NEG_INFINITY, f64::max);
    if !(last.is_finite() && last > split) {
        return Err("calibration has no held-out records after its split".into());
    }
    Ok(last - split)
}

/// The evidence chain of a release's statistical qualification (final
/// design §9.4): recomputes the calibration from the dataset and plan and
/// requires the release to carry exactly its result: the same data
/// identity, calibration identity, fitted program and component
/// qualifications (so a hand-written or edited score is refused). Offline
/// and deterministic; the live service checks the release identity only.
pub fn verify_calibration(
    release: &mm_core::contracts::ModelRelease,
    plan: &Plan,
    dataset_bytes: &[u8],
    action_evidence_bytes: Option<&[u8]>,
) -> Result<()> {
    use mm_core::joint::controller::fingerprint;
    let (build, _) = calibrate(plan, dataset_bytes, action_evidence_bytes)?;
    if build.prior_evidence_hash != release.prior_evidence_hash {
        return Err("calibration evidence: the dataset is not the release's prior evidence".into());
    }
    if build.program.calibration_version != release.program.calibration_version {
        return Err("calibration evidence: plan or fit report differs from the release's".into());
    }
    if build.qualifications != release.qualifications {
        return Err(
            "calibration evidence: component qualifications differ from the recomputed ones".into(),
        );
    }
    if fingerprint(&build.program)? != fingerprint(&release.program)? {
        return Err("calibration evidence: fitted program differs from the release's".into());
    }
    Ok(())
}

/// The release's component qualifications (final design §9.4), from the
/// held-out part of this calibration's own market/delivery component fits,
/// against their declared baseline where present (Hawkes: the Poisson rates;
/// a delay hazard: its prior). Dense observed-program diagnostics do not
/// certify the Joint filter and are excluded. Mean-reverting fits report
/// held-out coverage, not a likelihood, and are not listed. A component that scores
/// worse than its baseline fails the calibration here. Public data cannot
/// qualify own-order execution; paired wealth summaries are computed separately.
pub fn qualifications(
    report: &Report,
    report_sha256: &str,
    source_sha256: &str,
    holdout_seconds: f64,
) -> Result<Vec<mm_core::contracts::ComponentQualification>> {
    use mm_core::contracts::ComponentQualification;
    let split_time = report
        .split_time
        .ok_or("calibration has no train/held-out split; no component can qualify")?;
    // The Hawkes qualification is of the law the release runs. A generated
    // joint release runs the physical-time law (exchange event clock), not
    // the receive-clock fit made beside it: qualifying the kernel by the
    // other clock's fit would admit a law that was never scored. A law the
    // mandate supplied has no held-out score in this calibration at all, so
    // no market:hawkes qualification is minted and admission refuses it.
    let released_hawkes = if report.physical_hawkes_supplied {
        None
    } else {
        report.physical_hawkes.as_ref().or(report.hawkes.as_ref())
    };
    let hawkes_parameters_sha256 = released_hawkes
        .and_then(|fit| fit.parameters.as_ref())
        .map(mm_core::joint::controller::fingerprint)
        .transpose()?;
    let rescaled = released_hawkes
        .and_then(|fit| fit.holdout_calibration.as_ref())
        .map(|c| (c.mean, c.standard_error));
    let mut out = Vec::new();
    let mut unknown = Vec::new();
    let mut push = |component: String,
                    samples: usize,
                    score: Option<f64>,
                    baseline: Option<(&str, Option<f64>)>| {
        if let (true, Some(score)) = (samples > 0, score) {
            let (baseline, baseline_log_likelihood) = match baseline {
                Some((name, Some(value))) => (Some(name.to_string()), Some(value)),
                // A declared baseline without a held-out score is Unknown:
                // the component cannot qualify by omitting the comparison.
                Some((name, None)) => {
                    unknown.push(format!("{component} (baseline {name})"));
                    return;
                }
                None => (None, None),
            };
            let holdout_rescaled_mean = if component == "market:hawkes" {
                rescaled
            } else {
                None
            };
            let parameter_identity = if component == "market:hawkes" {
                hawkes_parameters_sha256.clone()
            } else {
                None
            };
            out.push(ComponentQualification {
                component,
                hawkes_parameters_sha256: parameter_identity,
                dataset_sha256: report.dataset_sha256.clone(),
                plan_sha256: report.plan_sha256.clone(),
                report_sha256: report_sha256.to_string(),
                source_sha256: source_sha256.to_string(),
                holdout_seconds,
                holdout_rescaled_mean,
                split_time,
                holdout_samples: samples as u64,
                holdout_log_likelihood: score,
                baseline,
                baseline_log_likelihood,
            });
        }
    };
    for (feature, fit) in &report.diffusion {
        push(
            format!("market:diffusion:{feature}"),
            fit.holdout_increments,
            fit.holdout_log_likelihood,
            None,
        );
    }
    if let Some(fit) = &report.mark_diffusion {
        push(
            "market:diffusion:mark".into(),
            fit.holdout_increments,
            fit.holdout_log_likelihood,
            None,
        );
    }
    if let Some(fit) = released_hawkes {
        push(
            "market:hawkes".into(),
            fit.holdout_events,
            fit.holdout_log_likelihood,
            Some(("poisson", fit.holdout_poisson_log_likelihood)),
        );
    }
    for (id, fit) in &report.latency {
        push(
            format!("delivery:latency:{id}"),
            fit.holdout_samples,
            fit.holdout_log_likelihood,
            Some(("prior", fit.holdout_prior_log_likelihood)),
        );
    }
    // `observed` is explicitly a Dense diagnostic score. Even a finite,
    // improved held-out likelihood is not evidence for the Joint filter.
    // Keep it in the report, never mint a market component qualification.
    if !unknown.is_empty() {
        return Err(format!(
            "calibration: declared baselines without a held-out score (Unknown): {}",
            unknown.join(", ")
        ));
    }
    for q in &out {
        q.admit(&report.dataset_sha256)?;
    }
    Ok(out)
}

/// Public trade delivery delay with the clock offset (#96). For a public
/// trade, receive (local wall) − exchange time = delay − (server − local), so
/// with the dataset's `/fapi/v1/time` bounds (L, H) on server − local each
/// sample's delay lies in [raw + L, raw + H]. Every sample is kept (a
/// negative raw value is clock offset, not an outlier to drop).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicDelivery {
    pub samples: u64,
    /// Samples with receive − exchange < 0 (offset evidence, retained).
    pub negative_raw: u64,
    pub raw_mean_seconds: f64,
    /// Envelope of server − local bounds over the dataset's clock queries.
    pub offset_ms: (i64, i64),
    /// Enclosure of the mean delivery delay.
    pub mean_delay_seconds: (f64, f64),
}
