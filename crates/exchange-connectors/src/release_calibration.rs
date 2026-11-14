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
use crate::{
    Result,
    training_export::{Annotation, Dataset},
};
use mm_core::{
    contracts::ReleaseBuild,
    joint::{
        fitting::{
            self, DiffusionFit, DiffusionRequest, EventWindow, HawkesFit, HawkesRequest,
            LatencyFit, LatencyRequest, ProgramFit, ProgramFitRequest,
        },
        hawkes::EventKind,
        latency::{Hazard, Sample},
        numeric::FitOptions,
        observed_training::RateField,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    mm_core::journal::hex(&digest)
}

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
    pub name: String,
    pub prior: Hazard,
    /// Own-order delay samples. A public recording has none.
    #[serde(default)]
    pub samples: Vec<Sample>,
    pub ridge: f64,
    pub options: FitOptions,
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
    let same = |a: &dyn erased::Json, b: &dyn erased::Json| a.json() == b.json();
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
mod erased {
    pub trait Json {
        fn json(&self) -> serde_json::Value;
    }
    impl<T: serde::Serialize> Json for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
        }
    }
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
            estimate_sha256: crate::passive_replay::sha256_hex(bytes),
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
    let dataset_sha256 = sha256_hex(dataset_bytes);
    let plan_sha256 = sha256_hex(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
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
        let series = dataset
            .sequences
            .iter()
            .map(|s| {
                let mut v = Vec::new();
                if let Some(Some(x)) = s.initial_features.get(target.feature) {
                    v.push((s.start, *x));
                }
                for r in &s.received {
                    if let Some(Some(x)) = r.features.get(target.feature) {
                        v.push((r.end, *x));
                    }
                }
                v
            })
            .collect();
        let fit = fitting::fit_diffusion(&DiffusionRequest {
            series,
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
            no_data.push(format!(
                "delay hazard {}: no data, conservative prior kept",
                l.name
            ));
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
    let mut report = Report {
        split_time,
        adverse_selection_sha256,
        adverse_selection: adverse_applied,
        dataset_sha256: dataset_sha256.clone(),
        plan_sha256,
        calibration_version: String::new(),
        diffusion,
        hawkes,
        hawkes_marks,
        latency,
        observed,
        no_data,
        caveats,
    };
    let report_sha256 = sha256_hex(&serde_json::to_vec(&report).map_err(|e| e.to_string())?);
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
        assert_eq!(
            adverse.estimate_sha256,
            crate::passive_replay::sha256_hex(&bytes)
        );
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

/// Inputs of [`exit_cost_table`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitTableRequest {
    /// Table rows `|q| = 1..=maximum_lots` (contract lots).
    pub maximum_lots: i64,
    /// Taker fee rate (fraction of notional), explicit: the account's rate
    /// is not in public data.
    pub taker_fee_rate: f64,
    /// Conservative quantile of the per-sample cost, e.g. 0.95.
    pub quantile: f64,
    /// Official mark support in ticks: lots the visible book cannot take
    /// are closed at the support edge (sell at the minimum, buy at the
    /// maximum), never at the mark.
    pub minimum_mark_ticks: f64,
    pub maximum_mark_ticks: f64,
    /// One sample per this many exchange seconds of a valid book.
    pub sample_seconds: f64,
}
/// Exit cost table of `|q| = 1..=maximum_lots`, tick·lots relative to the
/// book mid, the worse of closing a long and a short.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitTable {
    pub request: ExitTableRequest,
    pub samples: usize,
    /// Samples (per row) where the visible depth (within the decoder's
    /// coverage) could not take the row's lots on at least one side.
    pub short_depth_samples: Vec<usize>,
    /// Empirical quantile of the cost excluding / including the taker
    /// fee, before the convex majorant.
    pub empirical_slippage_ticks: Vec<f64>,
    pub empirical_cost_ticks: Vec<f64>,
    /// Convex nondecreasing majorant of the empirical slippage: what
    /// `compile::EdgeAccounting::exit_cost_ticks` takes (the contract fee
    /// is charged there).
    pub slippage_ticks: Vec<f64>,
    /// Convex majorant of the cost including the taker fee (reported).
    pub cost_ticks: Vec<f64>,
}
/// Smallest-step convex nondecreasing majorant through `(0, 0)`:
/// `f(k) = max(c_k, 2 f(k-1) - f(k-2), f(k-1))`.
fn convex_majorant(c: &[f64]) -> Vec<f64> {
    let mut f: Vec<f64> = Vec::with_capacity(c.len());
    for (k, v) in c.iter().enumerate() {
        let (a, b) = match k {
            0 => (0.0, 0.0),
            1 => (f[0], 0.0),
            _ => (f[k - 1], f[k - 2]),
        };
        f.push(v.max(2.0 * a - b).max(a).max(0.0));
    }
    f
}
fn quantile_of(values: &mut [f64], q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let i = ((q * values.len() as f64).ceil() as usize).clamp(1, values.len()) - 1;
    values[i]
}
/// Per-sample exit costs `(slippage, cost with fee)` of closing `lots`
/// lots, tick·lots, on side `side` (1: buy back a short from the asks,
/// -1: sell a long to the bids), and whether the depth was short.
fn sweep_cost(
    book: &mm_core::facts::Book,
    side: i8,
    lots: i64,
    mid_ticks: f64,
    request: &ExitTableRequest,
) -> Result<(f64, f64, bool)> {
    let units = &book.units;
    let quantity = lots
        .checked_mul(units.lot)
        .ok_or("exit quantity overflow")?;
    let sweep = book.sweep(side, quantity)?;
    let unit = (units.tick as f64) * (units.lot as f64);
    let missing = (quantity - sweep.filled) as f64 / units.lot as f64;
    let edge = if side > 0 {
        request.maximum_mark_ticks
    } else {
        request.minimum_mark_ticks
    };
    let cash = sweep.gross_product_atoms as f64 / unit + missing * edge;
    let slip = if side > 0 {
        cash - lots as f64 * mid_ticks
    } else {
        lots as f64 * mid_ticks - cash
    };
    Ok((slip, slip + request.taker_fee_rate * cash, sweep.uncovered))
}
/// Exit cost table (design 4.2, `u(T,q,D) = X_close(q,D) - q m`) from a
/// sequence of canonical books (`mm_core::facts::Book`, as the production
/// decoder holds them): at each book every row sweeps the opposite side
/// level by level, pays the taker fee on the swept cash, and the lots the
/// covered depth cannot take are closed at the support edge. Each row
/// takes the `quantile` of the worse side, then the convex majorant.
pub fn exit_cost_table<'a>(
    books: impl IntoIterator<Item = &'a mm_core::facts::Book>,
    request: &ExitTableRequest,
) -> Result<ExitTable> {
    let r = request;
    if r.maximum_lots <= 0
        || r.maximum_lots > 100_000
        || !(r.taker_fee_rate.is_finite() && r.taker_fee_rate >= 0.0)
        || !(r.quantile > 0.0 && r.quantile <= 1.0)
        || !(r.minimum_mark_ticks.is_finite()
            && r.minimum_mark_ticks > 0.0
            && r.maximum_mark_ticks >= r.minimum_mark_ticks
            && r.maximum_mark_ticks.is_finite())
    {
        return Err("invalid exit table request".into());
    }
    let rows = r.maximum_lots as usize;
    let mut slips: Vec<[Vec<f64>; 2]> = vec![[vec![], vec![]]; rows];
    let mut costs: Vec<[Vec<f64>; 2]> = vec![[vec![], vec![]]; rows];
    let mut short = vec![0usize; rows];
    let mut samples = 0;
    for book in books {
        if book.invalid.is_some() || book.coverage.is_none() {
            continue;
        }
        let tick = book.units.tick as f64;
        let bid = book.bids.iter().next_back().map(|(p, _)| *p as f64 / tick);
        let ask = book.asks.iter().next().map(|(p, _)| *p as f64 / tick);
        let mid = match (bid, ask) {
            (Some(b), Some(a)) => (a + b) / 2.0,
            (Some(x), None) | (None, Some(x)) => x,
            (None, None) => continue,
        };
        samples += 1;
        for k in 0..rows {
            let mut thin = false;
            for (i, side) in [1i8, -1].into_iter().enumerate() {
                let (s, c, uncovered) = sweep_cost(book, side, k as i64 + 1, mid, r)?;
                slips[k][i].push(s);
                costs[k][i].push(c);
                thin |= uncovered;
            }
            short[k] += usize::from(thin);
        }
    }
    if samples == 0 {
        return Err("no valid book to sample the exit cost".into());
    }
    let worst = |rows: &mut Vec<[Vec<f64>; 2]>| -> Vec<f64> {
        rows.iter_mut()
            .map(|[a, b]| quantile_of(a, r.quantile).max(quantile_of(b, r.quantile)))
            .collect()
    };
    let empirical_slippage_ticks = worst(&mut slips);
    let empirical_cost_ticks = worst(&mut costs);
    Ok(ExitTable {
        request: r.clone(),
        samples,
        short_depth_samples: short,
        slippage_ticks: convex_majorant(&empirical_slippage_ticks),
        cost_ticks: convex_majorant(&empirical_cost_ticks),
        empirical_slippage_ticks,
        empirical_cost_ticks,
    })
}
/// [`exit_cost_table`] over a Binance recording (`bn` / `bnm` files,
/// decoded as production decodes them by
/// [`crate::passive_replay::BinanceFeed`]): one canonical book every
/// `sample_seconds` of exchange time while the book is valid.
pub fn binance_exit_cost_table<P: std::io::BufRead, M: std::io::BufRead>(
    public: P,
    market: M,
    symbol: &str,
    units: crate::Units,
    request: &ExitTableRequest,
) -> Result<ExitTable> {
    use crate::passive_replay::Feed;
    if !(request.sample_seconds.is_finite() && request.sample_seconds > 0.0) {
        return Err("invalid exit table sampling".into());
    }
    let step_ms = (request.sample_seconds * 1000.0).ceil() as u64;
    let mut feed = crate::passive_replay::BinanceFeed::new(public, market, symbol, units)?;
    let mut books = Vec::new();
    let mut next = 0u64;
    while let Some(events) = feed.next_events()? {
        let Some(t) = events.iter().map(|e| e.t).max() else {
            continue;
        };
        if t >= next && feed.valid() {
            books.push(feed.canonical().clone());
            next = t + step_ms;
        }
    }
    exit_cost_table(&books, request)
}

#[cfg(test)]
mod exit_table_tests {
    use super::*;
    use crate::release_template::tests as template;
    use mm_core::{
        facts::{Book, Coverage},
        joint::parametric::SideState,
    };

    fn units() -> crate::Units {
        crate::Units {
            price_decimals: 2,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        }
    }
    /// Book around 200 ticks: bids 199, 198, ... and asks 201, 202, ...,
    /// `depth[i]` lots at the i-th level of both sides.
    fn book(bids: &[i64], asks: &[i64]) -> Book {
        let mut b = Book::new(units(), 1000).unwrap();
        b.invalid = None;
        for (i, q) in bids.iter().enumerate() {
            b.bids.insert(199 - i as i64, *q);
        }
        for (i, q) in asks.iter().enumerate() {
            b.asks.insert(201 + i as i64, *q);
        }
        b.coverage = Some(Coverage {
            bid_floor: 199 - bids.len().max(1) as i64 + 1,
            ask_ceiling: 201 + asks.len().max(1) as i64 - 1,
        });
        b
    }
    fn request(lots: i64, taker: f64) -> ExitTableRequest {
        ExitTableRequest {
            maximum_lots: lots,
            taker_fee_rate: taker,
            quantile: 0.95,
            minimum_mark_ticks: 100.0,
            maximum_mark_ticks: 300.0,
            sample_seconds: 1.0,
        }
    }
    fn convex(t: &[f64]) -> bool {
        let mut prev = (0.0, 0.0);
        t.iter().all(|e| {
            let step = e - prev.0;
            let ok = step >= prev.1 - 1e-12 && step >= 0.0;
            prev = (*e, step);
            ok
        })
    }
    /// Terminal intercept of the no-order mode of each inventory and of the
    /// modes with a live order, of a release built with `table`.
    fn terminals(
        input: &crate::release_template::TemplateInput,
        table: &[f64],
    ) -> Vec<(i64, bool, bool, f64)> {
        let mut fitted = template::fitted(0.5);
        fitted.exit_cost_ticks = table.to_vec();
        let built = crate::release_template::program(input, &fitted).unwrap();
        let program = &built.build.program;
        let model = program.model().unwrap();
        let lot = program.contract.as_ref().unwrap().units().lot;
        let modes = program
            .execution
            .as_ref()
            .unwrap()
            .catalog
            .as_ref()
            .unwrap()
            .modes(lot)
            .unwrap();
        modes
            .iter()
            .zip(&model.modes)
            .map(|(c, m)| {
                let live = c
                    .sides
                    .iter()
                    .any(|(_, s)| matches!(s, SideState::Order { total_lots, filled_lots, .. } if total_lots > filled_lots));
                let empty = c.sides.iter().all(|(_, s)| *s == SideState::Empty);
                (c.inventory_lots, live, empty, m.terminal[0].intercept)
            })
            .collect()
    }
    fn flat(t: &[(i64, bool, bool, f64)], q: i64) -> f64 {
        t.iter()
            .find(|(i, _, empty, _)| *i == q && *empty)
            .unwrap()
            .3
    }
    /// Largest inventory whose every added lot still pays for itself when
    /// bought `edge` ticks through the mark: `u(k-1) - u(k) <= edge·tick_lot`.
    fn cap(t: &[(i64, bool, bool, f64)], top: i64, edge_money: f64) -> i64 {
        (1..=top)
            .take_while(|k| flat(t, *k - 1) - flat(t, *k) <= edge_money)
            .last()
            .unwrap_or(0)
    }

    // Thick → thin depth: the table rises row by row and stays convex; the
    // release's terminal value of the same inventory falls, and the largest
    // inventory worth carrying at a fixed edge falls.
    #[test]
    fn thinner_depth_lowers_the_terminal_value_and_the_inventory_cap() {
        let thick = exit_cost_table(&[book(&[5; 10], &[5; 10])], &request(4, 0.0)).unwrap();
        let thin = exit_cost_table(&[book(&[1; 10], &[1; 10])], &request(4, 0.0)).unwrap();
        // Thick: every lot at the touch, 1 tick from the mid.
        assert_eq!(thick.slippage_ticks, vec![1.0, 2.0, 3.0, 4.0]);
        // Thin: the k-th lot at level k, k ticks from the mid.
        assert_eq!(thin.slippage_ticks, vec![1.0, 3.0, 6.0, 10.0]);
        assert!(convex(&thin.slippage_ticks) && convex(&thick.slippage_ticks));
        let mut input = template::input(1);
        input.maximum_inventory_lots = 4;
        input.support.maximum_inventory_lots = 4;
        let (a, b) = (
            terminals(&input, &thick.slippage_ticks),
            terminals(&input, &thin.slippage_ticks),
        );
        for q in [-4, -2, 2, 3, 4] {
            assert!(flat(&b, q) < flat(&a, q), "{q}");
        }
        assert_eq!(flat(&a, 1), flat(&b, 1));
        assert_eq!(flat(&a, 0), flat(&b, 0));
        // The marginal lot of the thick book costs 1 tick plus the fee, of
        // the thin one k ticks plus the fee.
        let unit = flat(&a, 0) - flat(&a, 1);
        let (ca, cb) = (cap(&a, 4, unit * 1.01), cap(&b, 4, unit * 1.01));
        println!("terminal cap thick {ca} thin {cb}, unit {unit}");
        assert_eq!(ca, 4);
        assert!(cb < ca, "{cb}");
    }

    // Doubling the taker fee changes every terminal with a taker leg (any
    // inventory to close, or a live order that can fill before the closing
    // cancel is confirmed) and only those; the table's fee-inclusive cost
    // moves too.
    #[test]
    fn doubling_the_taker_fee_moves_every_terminal_with_a_taker_leg() {
        let t = exit_cost_table(&[book(&[1; 10], &[1; 10])], &request(4, 0.0004)).unwrap();
        let t2 = exit_cost_table(&[book(&[1; 10], &[1; 10])], &request(4, 0.0008)).unwrap();
        assert_eq!(t.slippage_ticks, t2.slippage_ticks);
        for (x, y) in t.cost_ticks.iter().zip(&t2.cost_ticks) {
            assert!(y > x);
        }
        let input = template::input(2);
        let mut doubled = input.clone();
        let schedule = doubled.contract.fee_schedule.as_mut().unwrap();
        schedule.taker_fee_millibp *= 2;
        let (a, b) = (
            terminals(&input, &t.slippage_ticks),
            terminals(&doubled, &t.slippage_ticks),
        );
        let mut legs = 0;
        for ((q, live, _, x), (_, _, _, y)) in a.iter().zip(&b) {
            if *q != 0 || *live {
                assert!(y < x, "q {q}: {x} -> {y}");
                legs += 1;
            } else {
                assert_eq!(x, y, "q {q}");
            }
        }
        assert!(legs > 0);
        // A live order at q = 0 adds the expected fill before confirmation.
        assert!(
            a.iter()
                .any(|(q, live, _, v)| *q == 0 && *live && *v < flat(&a, 0)),
            "pending exposure missing"
        );
    }

    // No depth on the side to cross: the lots close at the support edge,
    // not at the mark; the row is counted as short depth.
    #[test]
    fn empty_depth_closes_at_the_support_edge_not_the_mark() {
        let gone = exit_cost_table(&[book(&[], &[1; 10])], &request(3, 0.0)).unwrap();
        // Mid is the remaining best ask (201): a long sells at 100.
        assert_eq!(gone.empirical_slippage_ticks, vec![101.0, 202.0, 303.0]);
        assert_eq!(gone.short_depth_samples, vec![1, 1, 1]);
        // One lot of depth, then the edge.
        let one = exit_cost_table(&[book(&[1], &[1])], &request(2, 0.0)).unwrap();
        assert_eq!(one.empirical_slippage_ticks, vec![1.0, 1.0 + 100.0]);
        assert_eq!(one.short_depth_samples, vec![0, 1]);
        // A nonconvex empirical row is raised to the convex majorant.
        assert!(convex(&one.slippage_ticks));
        assert!(one.slippage_ticks[1] >= 101.0);
    }

    // Margin brackets: holding inventory costs the capital rate of its
    // maintenance margin (higher bracket, higher rate), and an inventory
    // domain whose maintenance exceeds the collateral is refused.
    #[test]
    fn maintenance_brackets_enter_the_value_and_bound_the_inventory() {
        use mm_core::{joint::compile::MarginCost, risk::Bracket};
        let mut input = template::input(1);
        input.maximum_inventory_lots = 2;
        input.support.maximum_inventory_lots = 2;
        let mut fitted = template::fitted(0.5);
        fitted.exit_cost_ticks = vec![1.0, 2.0];
        let built = crate::release_template::program(&input, &fitted).unwrap();
        let mut program = built.build.program.clone();
        let contract = program.contract.clone().unwrap();
        let accounting = program.edge_accounting.clone().unwrap();
        let price = accounting.maximum_mark_ticks.ceil() as i64 * contract.units().tick;
        let one = contract.notional(price, contract.units().lot).unwrap();
        // 1 lot in the first bracket (1%), 2 lots in the second (5%).
        let brackets = vec![
            Bracket {
                floor: 0,
                cap: one + 1,
                rate_numerator: 1,
                rate_denominator: 100,
                cumulative: 0,
            },
            Bracket {
                floor: one + 1,
                cap: i128::MAX / 4,
                rate_numerator: 5,
                rate_denominator: 100,
                cumulative: (one + 1) * 4 / 100,
            },
        ];
        let base = program.model().unwrap();
        let rate = |m: &mm_core::joint::belief_qvi::Model, i: usize| {
            m.modes[i].flows[0].wealth_rate[0].intercept
        };
        let modes = program
            .execution
            .as_ref()
            .unwrap()
            .catalog
            .as_ref()
            .unwrap()
            .modes(contract.units().lot)
            .unwrap();
        let index = |q: i64| modes.iter().position(|c| c.inventory_lots == q).unwrap();
        let mut with = accounting.clone();
        with.margin = Some(MarginCost {
            brackets: brackets.clone(),
            capital_rate_per_second: 1e-3,
            collateral_atoms: i128::MAX / 4,
        });
        program.edge_accounting = Some(with.clone());
        let charged = program.model().unwrap();
        assert_eq!(rate(&base, index(0)), rate(&charged, index(0)));
        let d1 = rate(&base, index(1)) - rate(&charged, index(1));
        let d2 = rate(&base, index(2)) - rate(&charged, index(2));
        assert!(d1 > 0.0 && d2 > 2.0 * d1, "{d1} {d2}");
        // Collateral covering one lot only: the two-lot domain is refused.
        let one_lot = mm_core::risk::maintenance(one, &brackets).unwrap();
        with.margin.as_mut().unwrap().collateral_atoms = one_lot;
        program.edge_accounting = Some(with);
        let refused = program.model().unwrap_err();
        assert!(refused.contains("shrink the inventory domain"), "{refused}");
    }

    /// The SOLUSDC exit table of a recorded Binance hour. Run with
    /// `EXIT_BN` / `EXIT_BNM` pointing at the decompressed `bn` / `bnm`
    /// files (or fifos): `cargo test ... -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn solusdc_exit_table_from_the_recording() {
        let (Ok(bn), Ok(bnm)) = (std::env::var("EXIT_BN"), std::env::var("EXIT_BNM")) else {
            panic!("set EXIT_BN and EXIT_BNM");
        };
        let open =
            |p: &str| std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(p).unwrap());
        let units = crate::Units {
            price_decimals: 4,
            quantity_decimals: 2,
            tick: 100,
            lot: 1,
        };
        let lots: i64 = std::env::var("EXIT_LOTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(500);
        let taker: f64 = std::env::var("EXIT_TAKER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0004);
        let table = binance_exit_cost_table(
            open(&bn),
            open(&bnm),
            "SOLUSDC",
            units,
            &ExitTableRequest {
                maximum_lots: lots,
                taker_fee_rate: taker,
                quantile: 0.95,
                minimum_mark_ticks: 5000.0,
                maximum_mark_ticks: 12000.0,
                sample_seconds: 1.0,
            },
        )
        .unwrap();
        println!("samples {}", table.samples);
        for k in [1usize, 2, 3, 4, 5, 10, 50, 100, 200, 300, 400, 500] {
            if k <= table.slippage_ticks.len() {
                println!(
                    "lots {k}: empirical slip {:.3} cost {:.3} | convex slip {:.3} cost {:.3} | short {}",
                    table.empirical_slippage_ticks[k - 1],
                    table.empirical_cost_ticks[k - 1],
                    table.slippage_ticks[k - 1],
                    table.cost_ticks[k - 1],
                    table.short_depth_samples[k - 1]
                );
            }
        }
    }
}
