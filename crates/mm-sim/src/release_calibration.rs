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
//! (held-out likelihood, calibration, and which parameters had no data and
//! kept the template's conservative prior). No fitted number is copied by
//! hand.
//!
//! The dataset must have been exported under the template's own
//! observation contract (features, rules, schema, labels, support): a
//! mismatch is refused, since the records would then not be what the
//! released model reads.
use crate::training_export::{Annotation, Dataset};
use exchange_connectors::Result;
use mm_core::{
    contracts::ReleaseBuild,
    joint::{
        belief_qvi::{Affine, Nonlinear},
        compile::Program as JointProgram,
        fitting::{
            self, DiffusionFit, DiffusionRequest, EventWindow, HawkesFit, HawkesRequest,
            LatencyFit, LatencyRequest, MeanRevertingFit, ProgramFit, ProgramFitRequest,
        },
        hawkes::EventKind,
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
    /// Index of the program's memory attachment that receives the fit.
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
    pub template: ReleaseBuild,
    pub holdout_fraction: f64,
    #[serde(default)]
    pub diffusion: Vec<DiffusionTarget>,
    #[serde(default)]
    pub mean_reverting: Vec<MeanRevertingTarget>,
    #[serde(default)]
    pub hawkes: Option<HawkesPlan>,
    #[serde(default)]
    pub latency: Vec<LatencyPlan>,
    #[serde(default)]
    pub observed: Option<ObservedPlan>,
    /// Own-fill labels whose fill is valued against the mark displaced by
    /// the adverse selection estimate (`markout-estimate`).
    #[serde(default)]
    pub adverse_selection: Option<AdverseSelectionPlan>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdverseSelectionTarget {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    /// Side of the own fill: 1 our bid, -1 our ask.
    pub side: i8,
    /// Price of the order against its own touch when it was posted.
    pub level_ticks: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdverseSelectionPlan {
    pub resets: Vec<AdverseSelectionTarget>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdverseSelectionApplied {
    pub label: String,
    pub side: i8,
    pub level_ticks: i64,
    /// Gate-resolution from-fill cells of that side and level.
    pub cells: usize,
    /// Of those, without a lower bound (too few blocks): ignored.
    pub cells_without_bound: usize,
    /// The most adverse lower bound over those cells and every horizon.
    pub displacement_bp: f64,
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
    pub dataset_sha256: String,
    pub plan_sha256: String,
    pub calibration_version: String,
    /// Model time (s) of the one train/held-out split every fit used.
    #[serde(default)]
    pub split_time: Option<f64>,
    pub diffusion: Vec<(usize, DiffusionFit)>,
    #[serde(default)]
    pub mean_reverting: Vec<(usize, MeanRevertingFit)>,
    pub hawkes: Option<HawkesFit>,
    pub hawkes_marks: Vec<MarkQuantity>,
    pub latency: Vec<(String, LatencyFit)>,
    pub observed: Option<ProgramFitSummary>,
    /// sha256 of the adverse selection estimate file, when one was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adverse_selection_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adverse_selection: Vec<AdverseSelectionApplied>,
    /// Every parameter kept at the template value for lack of data.
    pub no_data: Vec<String>,
    pub caveats: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramFitSummary {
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
    let t = &plan.template;
    let s = &dataset.spec;
    let same =
        |a: &dyn exchange_connectors::Json, b: &dyn exchange_connectors::Json| a.json() == b.json();
    if !same(&t.program.binding.features, &s.features)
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

/// Timestamp precision of the dataset's record times: the coarsest decade
/// 10^-k (k = 0..=9) of which every time is an integer multiple (within the
/// f64 spacing of the times, 8 ulp of the largest one), times the greatest
/// common divisor of the times in units of that decade, so that a
/// non-decimal clock (4 ms, 25 ms) is not read as the finer decade (which
/// would loosen the decay cap 1 / resolution). A decade below 4 times that
/// spacing (about 1e-5 s at epoch seconds) cannot be told apart from finer
/// stamps; the ladder stops at the last decade above it, which is coarser
/// than the true precision and so the safe side (it lowers the decay cap),
/// and no divisor is taken there.
pub fn timestamp_resolution(times: &[f64]) -> Result<f64> {
    if times.iter().any(|t| !t.is_finite()) {
        return Err("nonfinite record time".into());
    }
    let largest = times.iter().fold(0.0_f64, |m, t| m.max(t.abs()));
    let spacing = 8.0 * f64::EPSILON * largest.max(1.0);
    let mut resolution = 1.0;
    for k in 0..=9 {
        let candidate = 10f64.powi(-k);
        if candidate < 4.0 * spacing {
            break;
        }
        resolution = candidate;
        let multiple = times.iter().all(|t| {
            let q = t / candidate;
            (q - q.round()).abs() * candidate <= spacing
        });
        if multiple {
            let divisor = times
                .iter()
                .map(|t| (t / candidate).round().abs() as u64)
                .fold(0_u64, |a, b| {
                    let (mut a, mut b) = (a, b);
                    while b != 0 {
                        (a, b) = (b, a % b);
                    }
                    a
                });
            if divisor > 1 {
                resolution = candidate * divisor as f64;
            }
            break;
        }
    }
    Ok(resolution)
}

/// The Hawkes fit request `calibrate` runs for `h` on `dataset`: the events
/// of `hawkes_windows`, the timestamp resolution of every record time
/// (`timestamp_resolution` over the sequence starts and record ends) and
/// the plan's execution latency, which together set the decay cap
/// 1 / max(resolution, latency).
pub fn hawkes_request(
    h: &HawkesPlan,
    dataset: &Dataset,
    holdout_fraction: f64,
) -> Result<HawkesRequest> {
    let times: Vec<f64> = dataset
        .sequences
        .iter()
        .flat_map(|s| std::iter::once(s.start).chain(s.received.iter().map(|r| r.end)))
        .collect();
    Ok(HawkesRequest {
        kinds: h.channels.iter().map(|c| c.kind).collect(),
        windows: hawkes_windows(dataset, &h.channels),
        mark_edges: h.mark_edges.clone(),
        cap_multiple: h.cap_multiple,
        holdout_fraction,
        options: h.options.clone(),
        split_time: None,
        time_resolution: timestamp_resolution(&times)?,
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
            for (r, n) in s.received.iter().zip(notes) {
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
                for (r, Annotation { content, .. }) in s.received.iter().zip(notes) {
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

/// The model's adverse selection from an estimate file (`bytes` as
/// written by `markout-estimate`): for each target, the most adverse
/// worst-horizon lower bound of the estimate's from-fill cells of its side
/// and level (every spread, imbalance and trade size pooled by taking the
/// minimum; a cell without a bound is skipped, no bounded cell refuses).
/// Conservative by construction: the release values a fill at the worst
/// bounded cell it could come from.
pub fn adverse_selection_resets(
    plan: &AdverseSelectionPlan,
    bytes: &[u8],
) -> Result<(
    mm_core::joint::compile::AdverseSelection,
    Vec<AdverseSelectionApplied>,
)> {
    use mm_core::joint::compile::{AdverseSelection, AdverseSelectionReset};
    let estimate: crate::passive_replay::Estimate =
        serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if estimate.format != crate::passive_replay::ESTIMATE_FORMAT {
        return Err("not an adverse selection estimate".into());
    }
    let mut resets = Vec::new();
    let mut applied = Vec::new();
    for t in &plan.resets {
        let cells: Vec<_> = estimate
            .from_fill
            .gate_cells
            .iter()
            .filter(|c| c.key.side == t.side && c.key.level_ticks == t.level_ticks)
            .collect();
        let bounded: Vec<f64> = cells.iter().filter_map(|c| c.worst_lower_bp()).collect();
        let displacement_bp = bounded.iter().copied().reduce(f64::min).ok_or_else(|| {
            format!(
                "adverse selection estimate has no bounded cell for side {} level {}",
                t.side, t.level_ticks
            )
        })?;
        resets.push(AdverseSelectionReset {
            mode: t.mode,
            flow: t.flow.clone(),
            label: t.label.clone(),
            side: t.side,
            displacement_bp,
        });
        applied.push(AdverseSelectionApplied {
            label: t.label.clone(),
            side: t.side,
            level_ticks: t.level_ticks,
            cells: cells.len(),
            cells_without_bound: cells.len() - bounded.len(),
            displacement_bp,
        });
    }
    Ok((
        AdverseSelection {
            estimate_sha256: exchange_connectors::hash(bytes),
            resets,
        },
        applied,
    ))
}

/// The calibration's time split: the `holdout_fraction` quantile of every
/// record's end time over all sequences (`None` without records).
pub fn split_time(dataset: &Dataset, holdout_fraction: f64) -> Result<Option<f64>> {
    if !(holdout_fraction > 0.0 && holdout_fraction < 1.0) {
        return Err("holdout fraction must be in (0, 1)".into());
    }
    let mut times: Vec<f64> = dataset
        .sequences
        .iter()
        .flat_map(|s| s.received.iter().map(|r| r.end))
        .collect();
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
            for r in &s.received {
                if let Some(Some(x)) = r.features.get(feature) {
                    v.push((r.end, *x));
                }
            }
            v
        })
        .collect()
}

/// Runs the plan on the dataset (`dataset_bytes` are the dataset file's
/// bytes, which identify it). Returns the build request and the report.
pub fn calibrate(plan: &Plan, dataset_bytes: &[u8]) -> Result<(ReleaseBuild, Report)> {
    calibrate_with(plan, dataset_bytes, None)
}
/// As [`calibrate`], with the adverse selection estimate file the plan's
/// `adverse_selection` targets read (required exactly when it has some).
pub fn calibrate_with(
    plan: &Plan,
    dataset_bytes: &[u8],
    adverse_selection: Option<&[u8]>,
) -> Result<(ReleaseBuild, Report)> {
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    check_contract(plan, &dataset)?;
    let mut latency_ids = std::collections::BTreeSet::new();
    for target in &plan.latency {
        if target.name.is_empty() || !latency_ids.insert(target.name.as_str()) {
            return Err("latency calibration ids must be non-empty and unique".into());
        }
    }
    let dataset_sha256 = exchange_connectors::hash(dataset_bytes);
    let plan_sha256 =
        exchange_connectors::hash(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
    let mut build = plan.template.clone();
    let offset = build.program.hidden_states - 1;
    // One time split for every fit and every statistic of this
    // calibration: records ending at or before it train, the rest are held
    // out (audit review D: no fit or mark quantity reads held-out records,
    // and all fits hold out the same span).
    let split_time = split_time(&dataset, plan.holdout_fraction)?;
    let mut no_data = Vec::new();
    let mut caveats = vec![
        "fitted on a replayed public recording; not verified against a live venue".to_string(),
        "public data holds no own-order fills, queue outcomes or delays: those parameters keep the template's prior".to_string(),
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
                "Hawkes: {} records share timestamps at resolution {} s and were imputed inside their cells; approximate decay bias {:.1}% at beta*delta = {:.2}",
                t.tied_records,
                t.time_resolution,
                100.0 * t.approximate_decay_bias,
                t.beta_times_resolution
            ));
        }
        let attachment = build
            .program
            .memory
            .get_mut(h.memory)
            .ok_or("Hawkes plan names an absent memory attachment")?;
        match &fit.parameters {
            Some(p) => {
                if attachment.axes.len() != p.channels.len()
                    || attachment.axes.iter().any(|a| a.len() != p.beta.len())
                {
                    return Err("memory attachment axes do not match the fitted Hawkes law".into());
                }
                attachment.parameters = p.clone();
            }
            None => no_data.push("Hawkes parameters".into()),
        }
        let marks: Vec<(String, usize)> = attachment
            .received_marks
            .iter()
            .map(|(l, c, _)| (l.clone(), *c))
            .collect();
        hawkes_marks = label_mark_quantities(&dataset, &marks, &h.channels, split_time);
        for (entry, q) in attachment.received_marks.iter_mut().zip(&hawkes_marks) {
            if q.status == fitting::NO_DATA {
                no_data.push(format!("excitation mark of label {}", q.label));
            } else {
                entry.2.quantity = q.quantity;
            }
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

    let (adverse_selection_sha256, adverse_applied) =
        match (&plan.adverse_selection, adverse_selection) {
            (Some(p), Some(bytes)) => {
                let (a, applied) = adverse_selection_resets(p, bytes)?;
                let sha = a.estimate_sha256.clone();
                build.program.adverse_selection = Some(a);
                (Some(sha), applied)
            }
            (None, None) => (None, vec![]),
            _ => {
                return Err(
                    "the plan's adverse selection targets and the estimate file go together".into(),
                );
            }
        };
    if !no_data.is_empty() {
        return Err(format!(
            "calibration has requested targets without data; refusing to emit a ReleaseBuild: {}",
            no_data.join(", ")
        ));
    }
    let mut report = Report {
        split_time,
        adverse_selection_sha256,
        adverse_selection: adverse_applied,
        dataset_sha256: dataset_sha256.clone(),
        plan_sha256,
        calibration_version: String::new(),
        diffusion,
        mean_reverting,
        hawkes,
        hawkes_marks,
        latency,
        observed,
        no_data,
        caveats,
    };
    let report_sha256 =
        exchange_connectors::hash(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
    // fit-v3: the timestamp resolution is the decade times the common
    // divisor of the record times, so a non-decimal clock (4 ms) is no
    // longer read as the finer decade (`timestamp_resolution`).
    // fit-v2: Hawkes fits cap the decay at 1/max(timestamp resolution,
    // execution latency), impute tied records inside their cells and report
    // it (HawkesPlan.execution_latency_seconds, HawkesFit.tie_imputation).
    // fit-v1 fits had neither.
    report.calibration_version = format!(
        "fit-v3:dataset={}:plan={}:report={}",
        &dataset_sha256[..16],
        &report.plan_sha256[..16],
        &report_sha256[..16]
    );
    if let Some(a) = &report.adverse_selection_sha256 {
        report
            .calibration_version
            .push_str(&format!(":as={}", &a[..16]));
    }
    build.program.calibration_version = report.calibration_version.clone();
    build.prior_evidence_hash = dataset_sha256;
    Ok((build, report))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mm_core::joint::adverse_selection::{self as a, CellKey, Measure, Sample};

    pub(crate) fn estimate(samples: &[Sample]) -> Vec<u8> {
        let options = a::Options {
            horizons_s: vec![1.0, 5.0],
            block_ns: 100,
            z: 1.645,
            prior_mean_bp: -3.0,
            prior_samples: 10.0,
            minimum_blocks: 3,
            interval: (0.1, 0.9),
            holdout_fraction: 0.3,
        };
        let e = crate::passive_replay::Estimate {
            format: crate::passive_replay::ESTIMATE_FORMAT.into(),
            inputs: vec![],
            plan_sha256: "0".repeat(64),
            plan: serde_json::from_value(serde_json::json!({
                "sampling": {"symbol": "X", "tick": 1.0, "lot": 1.0, "order_lots": 1.0,
                    "interval_ms": 1, "maximum_rest_ms": 1, "levels": [0], "match_ms": 1,
                    "latency_ms": 0, "horizons_s": [1.0, 5.0],
                    "bins": {"imbalance_permille": [], "spread_cap": 2, "volume_lots": [1.0]}},
                "options": options,
            }))
            .unwrap(),
            sampling: Default::default(),
            from_placement: a::table(samples, Measure::FromPlacement, &options).unwrap(),
            from_fill: a::table(samples, Measure::FromFill, &options).unwrap(),
            from_price: None,
            calibration_from_placement: a::calibrate(samples, Measure::FromPlacement, &options)
                .unwrap(),
            calibration_from_fill: a::calibrate(samples, Measure::FromFill, &options).unwrap(),
            caveats: vec![],
        };
        serde_json::to_vec(&e).unwrap()
    }
    pub(crate) fn sample(spread: i64, t: u64, v: f64) -> Sample {
        Sample {
            key: CellKey {
                side: 1,
                level_ticks: 0,
                spread_ticks: spread,
                imbalance_bin: 0,
                volume_bin: Some(0),
                reference_bin: None,
                hidden: None,
                since_change_bin: None,
            },
            time_ns: t,
            from_placement_bp: vec![v, v],
            from_fill_bp: vec![v - 1.0, v - 2.0],
            from_price_bp: vec![],
        }
    }

    // Audit C3 / A3: the model's fill displacement comes from the estimate
    // file (its sha256 bound), as the most adverse bounded cell.
    #[test]
    fn the_fill_displacement_is_read_from_the_estimate_not_typed() {
        let mut samples: Vec<Sample> = (0..300).map(|i| sample(1, i * 50, 1.0)).collect();
        samples.extend((0..300).map(|i| sample(2, i * 50, -2.0)));
        // A third cell with too few blocks has no bound and is ignored.
        samples.push(sample(3, 0, 50.0));
        let bytes = estimate(&samples);
        let plan = AdverseSelectionPlan {
            resets: vec![AdverseSelectionTarget {
                mode: 0,
                flow: "keep".into(),
                label: "fill".into(),
                side: 1,
                level_ticks: 0,
            }],
        };
        let (adverse, applied) = adverse_selection_resets(&plan, &bytes).unwrap();
        assert_eq!(adverse.estimate_sha256, exchange_connectors::hash(&bytes));
        assert_eq!(applied[0].cells, 3);
        assert_eq!(applied[0].cells_without_bound, 1);
        // Spread-2 cell, 5 s horizon: -4 bp shrunk a little toward -3,
        // minus its error: below -4 and above -4.5.
        let d = adverse.resets[0].displacement_bp;
        assert!(d < -3.9 && d > -4.5, "{d}");
        // A side without any bounded cell is refused.
        let mut other = plan.clone();
        other.resets[0].side = -1;
        assert!(adverse_selection_resets(&other, &bytes).is_err());
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::timestamp_resolution;

    /// The resolution is the coarsest decade every record time is a
    /// multiple of, and never finer than the f64 spacing of the times.
    #[test]
    fn timestamp_resolution_follows_the_data_precision() {
        let epoch = 1_731_000_000.0;
        let ms: Vec<f64> = (0..50).map(|i| epoch + i as f64 * 0.137).collect();
        assert_eq!(timestamp_resolution(&ms).unwrap(), 1e-3);
        let tenth: Vec<f64> = (0..50).map(|i| epoch + i as f64 * 0.7).collect();
        assert_eq!(timestamp_resolution(&tenth).unwrap(), 0.1);
        let seconds: Vec<f64> = (0..50).map(|i| epoch + i as f64).collect();
        assert_eq!(timestamp_resolution(&seconds).unwrap(), 1.0);
        // Nanosecond stamps at epoch seconds: the f64 spacing (8 ulp) is
        // about 3e-6 s, so no decade below 1e-5 is claimed.
        let ns: Vec<f64> = (0..50)
            .map(|i| (1_731_000_000_000_000_000u64 + i * 123_457) as f64 / 1e9)
            .collect();
        let r = timestamp_resolution(&ns).unwrap();
        assert!((1e-5..=1e-4).contains(&r), "{r}");
        // Small relative times keep their full precision: multiples of
        // 1.3 us (13 units of the 1e-7 decade).
        let us: Vec<f64> = (0..50).map(|i| i as f64 * 1.3e-6).collect();
        let r = timestamp_resolution(&us).unwrap();
        assert!((r - 1.3e-6).abs() < 1e-18, "{r}");
        let us: Vec<f64> = (0..50).map(|i| (1 + 13 * i) as f64 * 1e-7).collect();
        assert_eq!(timestamp_resolution(&us).unwrap(), 1e-7);
        assert!(timestamp_resolution(&[f64::NAN]).is_err());
    }

    /// Review finding: a non-decimal grid was read as the finer decade (a
    /// 4 ms clock as 1 ms), which loosens the decay cap 1 / resolution. The
    /// resolution is the decade times the greatest common divisor of the
    /// times in decade units: 4 ms, 75 ms, and 0.3 s for steps of 0.3 s from
    /// an epoch that is itself a multiple of 0.3 s (1 731 000 000 = 3 *
    /// 577 000 000); steps of 0.7 s from it share no factor and stay 0.1 s.
    #[test]
    fn timestamp_resolution_finds_non_decimal_grids() {
        let epoch = 1_731_000_000.0;
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-12 * b;
        let grid = |step: f64| -> f64 {
            let times: Vec<f64> = (0..50).map(|i| epoch + i as f64 * step).collect();
            timestamp_resolution(&times).unwrap()
        };
        assert!(close(grid(0.004), 0.004), "{}", grid(0.004));
        assert!(close(grid(0.075), 0.075), "{}", grid(0.075));
        assert!(close(grid(0.3), 0.3), "{}", grid(0.3));
        assert_eq!(grid(0.7), 0.1);
        assert_eq!(grid(0.137), 1e-3);
        assert_eq!(grid(1.0), 1.0);
    }
}
