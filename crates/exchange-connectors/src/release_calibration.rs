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
        execution_lift::{CancelAllocation, DelayLaw, DelayLaws, LawSource, QueueLaw},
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
    /// The markout horizon (seconds, one of the estimate's) the
    /// displacement is read at: the sample-weighted mean over the side's
    /// gate cells of their lower bounds at that horizon. Absent: the
    /// most adverse bounded cell over every horizon (the old rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_s: Option<f64>,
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
        let at = |c: &mm_core::joint::adverse_selection::CellEstimate, h: f64| {
            c.horizons
                .iter()
                .find(|x| (x.horizon_s - h).abs() < 1e-9)
                .and_then(|x| x.lower_bp)
                .map(|l| (l, c.samples as f64))
        };
        let displacement_bp = match plan.horizon_s {
            Some(h) => {
                let (sum, weight) = cells
                    .iter()
                    .filter_map(|c| at(c, h))
                    .fold((0.0, 0.0), |(s, w), (l, n)| (s + l * n, w + n));
                (weight > 0.0).then(|| sum / weight)
            }
            None => bounded.iter().copied().reduce(f64::min),
        }
        .ok_or_else(|| {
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
                signal_bin: None,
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
            horizon_s: None,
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

/// What [`queue_statistics`] counts and fits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueStatisticsOptions {
    /// Base units of one lot.
    pub lot_quantity: f64,
    /// Ahead classes of the queue law, lots, strictly increasing from 0.
    pub ahead_lots: Vec<f64>,
    /// Knots (seconds, from 0) of the public one-way delay hazard.
    pub delay_knots_seconds: Vec<f64>,
    /// Description of the recording (path, sha256) for the delay prior's
    /// source.
    pub recording: String,
    /// The instrument units of the replay feed (Binance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<crate::Units>,
}
/// Touch statistics of one side over the valid book time of a recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideQueueStatistics {
    pub side: i8,
    /// Seconds (exchange time) with a valid book and a touch on this side.
    pub exposure_seconds: f64,
    /// Lots traded against this side at (or through) its touch.
    pub traded_lots: f64,
    /// Trades against this side at or through its touch: each fills an
    /// order at the front.
    pub front_fills: u64,
    /// Decreases of the touch quantity not explained by trades, lots: the
    /// cancellations (an aggregate: trades and level updates are separate
    /// streams).
    pub cancelled_lots: f64,
    /// Seconds the touch quantity was in each ahead class, rounded up (an
    /// order joining behind the visible quantity has at least that much
    /// ahead); the last class also holds every larger quantity.
    pub class_seconds: Vec<f64>,
    /// Seconds the touch quantity exceeded the last class.
    pub beyond_last_class_seconds: f64,
    pub front_fills_per_second: f64,
    /// Front bound: the order at the front, every cancellation ahead.
    pub front: QueueLaw,
    /// Back bound: behind the whole visible touch quantity, no cancellation
    /// ever ahead (`passive_replay::QueueModel::Back`).
    pub back: QueueLaw,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStatistics {
    pub sides: Vec<SideQueueStatistics>,
    /// Prior delay laws: no own-order data (see `caveats`).
    pub delays: DelayLaws,
    /// Public receive-minus-exchange-time samples used, and refused
    /// (negative: clock offset).
    pub delay_samples: u64,
    pub negative_delays: u64,
    pub caveats: Vec<String>,
    pub feed_stats: BTreeMap<String, u64>,
}

/// Queue priors, fill and cancel intensities at the touch, and a prior of
/// the own-order delay laws, from a recorded public feed (Binance:
/// `passive_replay::BinanceFeed`).
///
/// - Queue position: an order joining the touch stands behind the visible
///   quantity. The time-weighted distribution of the touch quantity over
///   the ahead classes is the Back bound's prior; the Front bound puts it
///   first. The two bounds are solved separately (decision
///   identifiability, design 6.4).
/// - Intensities per second of valid touch time: lots traded against the
///   side at or through the touch, trades doing so (fills of a front
///   order), and touch decreases not explained by trades (cancellations).
/// - Delays: a public recording has no own orders. The prior of the
///   placement, cancel and notification delays is the recording's own
///   one-way delay `receive - exchange time` of depth and trade frames,
///   as a piecewise hazard with the maximum-likelihood rate per segment
///   (`events / exposure`), with every segment's rate capped at the
///   smallest one from the segment's start on (a heavier tail than the
///   data). Each law is `LawSource::ConservativePrior`: the own-order path
///   (request, matching engine queue, user data stream) is not observed,
///   so the error terms it touches stay unknown.
pub fn queue_statistics<F: crate::passive_replay::Feed + ?Sized>(
    feed: &mut F,
    options: &QueueStatisticsOptions,
) -> Result<QueueStatistics> {
    use crate::passive_replay::Event;
    let lot = options.lot_quantity;
    let classes = &options.ahead_lots;
    let knots = &options.delay_knots_seconds;
    if !lot.is_finite()
        || lot <= 0.0
        || classes.is_empty()
        || classes[0] != 0.0
        || classes.windows(2).any(|w| w[1] <= w[0])
        || knots.first() != Some(&0.0)
        || knots.windows(2).any(|w| w[1] <= w[0])
    {
        return Err("invalid queue statistics options".into());
    }
    struct Side {
        exposure_ms: f64,
        traded: f64,
        fills: u64,
        decreased: f64,
        class_ms: Vec<f64>,
        beyond_ms: f64,
    }
    let mut sides: Vec<Side> = (0..2)
        .map(|_| Side {
            exposure_ms: 0.0,
            traded: 0.0,
            fills: 0,
            decreased: 0.0,
            class_ms: vec![0.0; classes.len()],
            beyond_ms: 0.0,
        })
        .collect();
    let slot = |side: i8| usize::from(side < 0);
    let touch = |book: &crate::passive_replay::Book, side: i8| {
        if side > 0 {
            book.best_bid()
        } else {
            book.best_ask()
        }
    };
    // State as of the end of the previous input unit.
    type Touches = [Option<(i64, f64)>; 2];
    let mut previous: Option<(u64, Touches)> = None;
    let (mut exposure, mut events) = (vec![0.0; knots.len()], vec![0u64; knots.len()]);
    let (mut delay_samples, mut negative_delays) = (0u64, 0u64);
    while let Some(unit) = feed.next_events()? {
        let now = unit.iter().map(|e| e.t).max();
        for e in &unit {
            if matches!(e.event, Event::Delta(..) | Event::Trade { .. }) && e.t > 0 {
                let delay = (e.rx as f64 - e.t as f64 + 0.5) / 1000.0;
                if delay <= 0.0 {
                    negative_delays += 1;
                } else {
                    delay_samples += 1;
                    for (k, start) in knots.iter().enumerate() {
                        let end = knots.get(k + 1).copied().unwrap_or(f64::INFINITY);
                        if delay > *start {
                            exposure[k] += delay.min(end) - start;
                            if delay <= end {
                                events[k] += 1;
                            }
                        }
                    }
                }
            }
            let Some((_, touches)) = &previous else {
                continue;
            };
            match &e.event {
                Event::Trade {
                    price,
                    qty,
                    taker,
                    book_trade: true,
                    snapshot: false,
                } => {
                    let side = -*taker;
                    let Some((at, visible)) = touches[slot(side)] else {
                        continue;
                    };
                    let through = if side > 0 { *price < at } else { *price > at };
                    if *price == at || through {
                        let s = &mut sides[slot(side)];
                        s.traded += if through { visible } else { *qty } / lot;
                        s.fills += 1;
                    }
                }
                Event::Delta(side, price, qty, old)
                    if touches[slot(*side)].is_some_and(|(at, _)| at == *price) && qty < old =>
                {
                    sides[slot(*side)].decreased += (old - qty) / lot;
                }
                _ => {}
            }
        }
        let Some(now) = now else {
            continue;
        };
        if let Some((then, touches)) = &previous {
            let dt = now.saturating_sub(*then) as f64;
            for (k, t) in touches.iter().enumerate() {
                let Some((_, visible)) = t else {
                    continue;
                };
                let s = &mut sides[k];
                s.exposure_ms += dt;
                let ahead = visible / lot;
                match classes.iter().position(|a| *a >= ahead) {
                    Some(c) => s.class_ms[c] += dt,
                    None => {
                        s.class_ms[classes.len() - 1] += dt;
                        s.beyond_ms += dt;
                    }
                }
            }
        }
        previous = feed.valid().then(|| {
            let book = feed.book();
            (now, [touch(book, 1), touch(book, -1)])
        });
    }
    let mut caveats = vec![
        "queue: Binance USD-M has no hidden quantity at the touch; RPI orders are outside the visible book and trades are counted by their non-RPI quantity".into(),
        "cancellations: touch decreases less traded lots, aggregated over the recording (trades and depth updates are separate streams)".into(),
        "ahead classes are rounded up from the visible quantity; quantities beyond the last class are put in it (optimistic for them)".into(),
    ];
    let mut out = Vec::new();
    for (k, side) in [1i8, -1].into_iter().enumerate() {
        let s = &sides[k];
        let seconds = s.exposure_ms / 1000.0;
        if seconds <= 0.0 {
            return Err("no valid touch time in the recording".into());
        }
        let cancelled = (s.decreased - s.traded).max(0.0);
        let prior: Vec<f64> = s.class_ms.iter().map(|t| t / s.exposure_ms).collect();
        let mut front_prior = vec![0.0; classes.len()];
        front_prior[0] = 1.0;
        let law = |prior: Vec<f64>, allocation| QueueLaw {
            ahead_lots: classes.clone(),
            prior,
            traded_lots_per_second: s.traded / seconds,
            cancelled_lots_per_second: cancelled / seconds,
            allocation,
        };
        if s.beyond_ms > 0.0 {
            caveats.push(format!(
                "side {side}: touch above the last ahead class {:.1}% of the time",
                100.0 * s.beyond_ms / s.exposure_ms
            ));
        }
        out.push(SideQueueStatistics {
            side,
            exposure_seconds: seconds,
            traded_lots: s.traded,
            front_fills: s.fills,
            cancelled_lots: cancelled,
            class_seconds: s.class_ms.iter().map(|t| t / 1000.0).collect(),
            beyond_last_class_seconds: s.beyond_ms / 1000.0,
            front_fills_per_second: s.fills as f64 / seconds,
            front: law(front_prior, CancelAllocation::Front),
            back: law(prior, CancelAllocation::Back),
        });
    }
    // Piecewise MLE rate per segment, then a tail no lighter than the
    // smallest rate up to it.
    let rates: Vec<f64> = events
        .iter()
        .zip(&exposure)
        .map(|(n, x)| if *x > 0.0 { *n as f64 / x } else { 0.0 })
        .collect();
    let floor = rates
        .iter()
        .copied()
        .filter(|r| *r > 0.0)
        .fold(f64::INFINITY, f64::min);
    if !floor.is_finite() {
        return Err("no public delay samples in the recording".into());
    }
    let mut capped = Vec::with_capacity(rates.len());
    let mut running = f64::INFINITY;
    for r in rates {
        let r = if r > 0.0 { r } else { floor };
        running = running.min(r);
        capped.push(running);
    }
    let hazard = Hazard {
        knots: knots.clone(),
        log_rates: capped.iter().map(|r| r.ln()).collect(),
        coefficients: vec![],
    };
    hazard.validate()?;
    let prior = |path: &str| DelayLaw {
        hazard: hazard.clone(),
        features: vec![],
        source: LawSource::ConservativePrior {
            description: format!(
                "{path}: no own-order data; the public one-way delay (receive - exchange time) of {delay_samples} depth/trade frames of {}, segment rates capped non-increasing (heavier tail); assumes the own path is no faster than the public feed, local clock offset not corrected ({negative_delays} negative samples refused)",
                options.recording
            ),
        },
    };
    Ok(QueueStatistics {
        sides: out,
        delays: DelayLaws {
            place_effective: prior("send to effective of a post"),
            cancel_effective: prior("send to effective of a cancel"),
            notification: prior("effective to received of an own-order notification"),
        },
        delay_samples,
        negative_delays,
        caveats,
        feed_stats: feed.stats(),
    })
}

#[cfg(test)]
mod queue_statistics_tests {
    use super::*;
    use crate::passive_replay::{Book, Event, Feed, Stamped};

    /// Units of `(events, book after them)`.
    struct Script {
        units: std::collections::VecDeque<(Vec<Stamped>, Book)>,
        book: Book,
    }
    impl Feed for Script {
        fn next_events(&mut self) -> Result<Option<Vec<Stamped>>> {
            Ok(self.units.pop_front().map(|(e, b)| {
                self.book = b;
                e
            }))
        }
        fn book(&self) -> &Book {
            &self.book
        }
        fn valid(&self) -> bool {
            true
        }
        fn stats(&self) -> BTreeMap<String, u64> {
            BTreeMap::new()
        }
    }
    fn book(bid: f64, ask: f64) -> Book {
        Book {
            bids: [(99, bid)].into_iter().collect(),
            asks: [(101, ask)].into_iter().collect(),
        }
    }
    fn at(t: u64, delay: u64, event: Event) -> Stamped {
        Stamped {
            t,
            rx: t + delay,
            event,
        }
    }

    /// Bid touch 3 lots for 1 s, then a sell trade of 1 lot at the touch
    /// and a cancellation of 1 lot (the level falls by 2), then 1 lot for
    /// 1 s. Ask touch 10 lots throughout, never traded.
    #[test]
    fn touch_statistics_give_the_front_and_back_queue_bounds() {
        let units = vec![
            (vec![at(1_000, 5, Event::Snapshot)], book(3.0, 10.0)),
            (
                vec![
                    at(
                        2_000,
                        5,
                        Event::Trade {
                            price: 99,
                            qty: 1.0,
                            taker: -1,
                            book_trade: true,
                            snapshot: false,
                        },
                    ),
                    at(2_000, 40, Event::Delta(1, 99, 1.0, 3.0)),
                ],
                book(1.0, 10.0),
            ),
            (
                vec![at(3_000, 5, Event::Delta(-1, 101, 10.0, 10.0))],
                book(1.0, 10.0),
            ),
        ];
        let mut feed = Script {
            units: units.into(),
            book: Book::default(),
        };
        let options = QueueStatisticsOptions {
            lot_quantity: 1.0,
            ahead_lots: vec![0.0, 2.0, 5.0],
            delay_knots_seconds: vec![0.0, 0.01],
            recording: "script".into(),
            units: None,
        };
        let stats = queue_statistics(&mut feed, &options).unwrap();
        let bid = &stats.sides[0];
        assert_eq!(bid.exposure_seconds, 2.0);
        assert_eq!(
            (bid.traded_lots, bid.front_fills, bid.cancelled_lots),
            (1.0, 1, 1.0)
        );
        // 3 lots → class 5 (rounded up) for 1 s, 1 lot → class 2 for 1 s.
        assert_eq!(bid.class_seconds, vec![0.0, 1.0, 1.0]);
        assert_eq!(bid.back.prior, vec![0.0, 0.5, 0.5]);
        assert_eq!(bid.front.prior, vec![1.0, 0.0, 0.0]);
        assert_eq!(bid.back.allocation, CancelAllocation::Back);
        assert_eq!(bid.front.allocation, CancelAllocation::Front);
        assert_eq!(bid.back.traded_lots_per_second, 0.5);
        assert_eq!(bid.back.cancelled_lots_per_second, 0.5);
        bid.back.validate().unwrap();
        bid.front.validate().unwrap();
        let ask = &stats.sides[1];
        assert_eq!(ask.class_seconds, vec![0.0, 0.0, 2.0]);
        assert_eq!(ask.beyond_last_class_seconds, 2.0);
        assert_eq!(ask.front_fills, 0);
        // Delays 5 ms (two frames) and 40 ms (one), each + 0.5 ms for the
        // millisecond resolution: every law is a prior with a tail no
        // lighter than its first segment.
        assert_eq!((stats.delay_samples, stats.negative_delays), (3, 0));
        let h = &stats.delays.notification.hazard;
        assert!(h.log_rates[1] <= h.log_rates[0]);
        assert!(matches!(
            stats.delays.place_effective.source,
            LawSource::ConservativePrior { .. }
        ));
        // Segment 0 (0, 10 ms]: 2 events over 2 * 5.5 + 10 ms; segment 1:
        // 1 event over 30.5 ms.
        let r0: f64 = 2.0 / (2.0 * 0.0055 + 0.01);
        let r1: f64 = 1.0 / 0.0305;
        assert!((h.log_rates[0] - r0.ln()).abs() < 1e-9);
        assert!((h.log_rates[1] - r1.ln()).abs() < 1e-9);
    }
}

/// The terminal close of the edge release (`compile::EdgeAccounting`,
/// `release_template::close_table`, `passive_replay::close_sweep`).
#[cfg(test)]
mod terminal_tests {
    use crate::passive_replay::{Book, CloseSweep, SamplingReport, close_sweep};
    use crate::release_template::{TemplateInput, close_table, program, tests as template};
    use mm_core::joint::{
        compile::{CloseCost, MarginCost},
        parametric::SideState,
    };

    fn table(per_lot: &[f64]) -> Vec<CloseCost> {
        per_lot
            .iter()
            .enumerate()
            .map(|(i, c)| CloseCost {
                lots: i as i64 + 1,
                ticks_per_lot: *c,
                taker_share: 1.0,
            })
            .collect()
    }
    /// (inventory, has a live order that can fill, all sides empty,
    /// terminal intercept) of every catalog mode.
    fn terminals(input: &TemplateInput, close: &[CloseCost]) -> Vec<(i64, bool, bool, f64)> {
        let mut fitted = template::fitted(0.5);
        fitted.close_ticks = close.to_vec();
        let built = program(input, &fitted).unwrap();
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
                let live = c.sides.iter().any(|(_, s)| {
                    matches!(s, SideState::Order { total_lots, filled_lots, .. } if total_lots > filled_lots)
                });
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

    // Thick → thin depth: the same inventory's terminal value falls, and
    // the largest inventory whose every added lot still pays for itself at
    // a fixed edge falls.
    #[test]
    fn thinner_depth_lowers_the_terminal_value_and_the_inventory_cap() {
        let mut input = template::input(1);
        input.maximum_inventory_lots = 4;
        input.support.maximum_inventory_lots = 4;
        // Thick: every lot at the touch (1 tick); thin: the k-th lot at
        // level k (per lot (1 + ... + k) / k).
        let thick = terminals(&input, &table(&[1.0, 1.0, 1.0, 1.0]));
        let thin = terminals(&input, &table(&[1.0, 1.5, 2.0, 2.5]));
        for q in [-4, -2, 2, 3, 4] {
            assert!(flat(&thin, q) < flat(&thick, q), "{q}");
        }
        assert_eq!(flat(&thin, 1), flat(&thick, 1));
        let unit = flat(&thick, 0) - flat(&thick, 1);
        let cap = |t: &[(i64, bool, bool, f64)]| {
            (1..=4)
                .take_while(|k| flat(t, k - 1) - flat(t, *k) <= unit * 1.01)
                .last()
                .unwrap_or(0)
        };
        assert_eq!(cap(&thick), 4);
        assert!(cap(&thin) < cap(&thick), "{}", cap(&thin));
    }

    // Doubling the taker fee lowers every terminal with a taker leg (an
    // inventory to close, or a live order that can fill before the closing
    // cancel is confirmed) and leaves the flat empty mode alone; a live
    // order at zero inventory carries the expected fill.
    #[test]
    fn doubling_the_taker_fee_moves_every_terminal_with_a_taker_leg() {
        let input = template::input(2);
        let mut doubled = input.clone();
        doubled
            .contract
            .fee_schedule
            .as_mut()
            .unwrap()
            .taker_fee_millibp *= 2;
        let close = table(&[1.0, 1.5, 2.0, 2.5]);
        let (a, b) = (terminals(&input, &close), terminals(&doubled, &close));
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
        assert!(
            a.iter()
                .any(|(q, live, _, v)| *q == 0 && *live && *v < flat(&a, 0))
        );
    }

    // No visible depth: the close is priced at the support edge, not at
    // the mark, and the table accepts it only with a support containing
    // the release's; the total close cost is raised to its convex
    // majorant.
    #[test]
    fn empty_depth_closes_at_the_support_edge_and_the_table_is_convex() {
        let mut book = Book::default();
        book.asks.insert(201, 1.0);
        // A long of 3 with no bids sells at the minimum mark 100.
        assert_eq!(
            close_sweep(&book, 1, 3.0, Some([100.0, 300.0])),
            (Some(100.0), false)
        );
        assert_eq!(close_sweep(&book, 1, 3.0, None), (None, false));
        // A short of 2 takes the one ask, the rest at the maximum.
        assert_eq!(
            close_sweep(&book, -1, 2.0, Some([100.0, 300.0])),
            (Some(250.5), false)
        );

        let mut input = template::input(1);
        input.maximum_inventory_lots = 3;
        let tick = input.contract.units().tick as f64;
        let support = [
            input.support.minimum_official_mark as f64 / tick,
            input.support.maximum_official_mark as f64 / tick,
        ];
        let units = input.contract.units();
        let sweep = |lots: i64, q95: f64, uncovered: u64, support: Option<[f64; 2]>| CloseSweep {
            quantity: (lots * units.lot) as f64 / 10f64.powi(i32::from(units.quantity_decimals)),
            samples: 10,
            uncovered,
            support_ticks: support,
            quantiles: Some((q95, q95, q95, q95)),
            ..Default::default()
        };
        let mut sampling = SamplingReport {
            close_sweep: vec![
                sweep(1, 1.0, 0, None),
                sweep(2, 3.0, 0, None),
                sweep(3, 3.0, 4, Some(support)),
            ],
            ..Default::default()
        };
        let t = close_table(&input, &sampling).unwrap();
        // Totals 1, 6, 9 are not convex; the majorant is 1, 6, 11.
        let totals: Vec<f64> = t.iter().map(|c| c.lots as f64 * c.ticks_per_lot).collect();
        assert!((totals[2] - 11.0).abs() < 1e-12, "{totals:?}");
        assert_eq!(&totals[..2], &[1.0, 6.0]);
        // A narrower support (or none) is refused.
        sampling.close_sweep[2].support_ticks = Some([support[0] + 1.0, support[1]]);
        assert!(close_table(&input, &sampling).is_err());
        sampling.close_sweep[2].support_ticks = None;
        assert!(close_table(&input, &sampling).is_err());
    }

    // Margin brackets: holding inventory costs the capital rate of its
    // maintenance margin (higher bracket, higher rate), and an inventory
    // domain whose maintenance exceeds the collateral is refused.
    #[test]
    fn maintenance_brackets_enter_the_value_and_bound_the_inventory() {
        use mm_core::risk::Bracket;
        let mut input = template::input(1);
        input.maximum_inventory_lots = 2;
        input.support.maximum_inventory_lots = 2;
        let built = program(&input, &template::fitted(0.5)).unwrap();
        let mut program = built.build.program.clone();
        let contract = program.contract.clone().unwrap();
        let accounting = program.edge_accounting.clone().unwrap();
        let price = accounting.maximum_mark_ticks.ceil() as i64 * contract.units().tick;
        let one = contract.notional(price, contract.units().lot).unwrap();
        // 1 lot in the first bracket (1 %), 2 lots in the second (5 %).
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
        let rate = |m: &mm_core::joint::belief_qvi::Model, i: usize| {
            m.modes[i].flows[0].wealth_rate[0].intercept
        };
        let base = program.model().unwrap();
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
        with.margin.as_mut().unwrap().collateral_atoms =
            mm_core::risk::maintenance(one, &brackets).unwrap();
        program.edge_accounting = Some(with);
        let refused = program.model().unwrap_err();
        assert!(refused.contains("shrink the inventory domain"), "{refused}");
    }
}
