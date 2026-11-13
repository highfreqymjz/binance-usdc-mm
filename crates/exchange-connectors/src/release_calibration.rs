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
    pub diffusion: Vec<(usize, DiffusionFit)>,
    pub hawkes: Option<HawkesFit>,
    pub hawkes_marks: Vec<MarkQuantity>,
    pub latency: Vec<(String, LatencyFit)>,
    pub observed: Option<ProgramFitSummary>,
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

/// Hawkes events from the dataset: public trades by aggressor side, at the
/// record's receive time, with their summed lots as the mark.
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
            })
        })
        .collect()
}
/// Mean actual lots of the records of each received-mark label, on the
/// side of its channel (audit A5: excitation by the observed mark, not a
/// compile-time constant).
pub fn label_mark_quantities(
    dataset: &Dataset,
    marks: &[(String, usize)],
    channels: &[HawkesChannelPlan],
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

/// Runs the plan on the dataset (`dataset_bytes` are the dataset file's
/// bytes, which identify it). Returns the build request and the report.
pub fn calibrate(plan: &Plan, dataset_bytes: &[u8]) -> Result<(ReleaseBuild, Report)> {
    let dataset: Dataset = serde_json::from_slice(dataset_bytes).map_err(|e| e.to_string())?;
    if dataset.format != crate::training_export::FORMAT {
        return Err("unknown training dataset format".into());
    }
    check_contract(plan, &dataset)?;
    let dataset_sha256 = sha256_hex(dataset_bytes);
    let plan_sha256 = sha256_hex(&serde_json::to_vec(plan).map_err(|e| e.to_string())?);
    let mut build = plan.template.clone();
    let offset = build.program.hidden_states - 1;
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
        let fit = fitting::fit_hawkes(&HawkesRequest {
            kinds: h.channels.iter().map(|c| c.kind).collect(),
            windows: hawkes_windows(&dataset, &h.channels),
            mark_edges: h.mark_edges.clone(),
            cap_multiple: h.cap_multiple,
            holdout_fraction: plan.holdout_fraction,
            options: h.options.clone(),
        })?;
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
        hawkes_marks = label_mark_quantities(&dataset, &marks, &h.channels);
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

    let mut report = Report {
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
    report.calibration_version = format!(
        "fit-v1:dataset={}:plan={}:report={}",
        &dataset_sha256[..16],
        &report.plan_sha256[..16],
        &report_sha256[..16]
    );
    build.program.calibration_version = report.calibration_version.clone();
    build.prior_evidence_hash = dataset_sha256;
    Ok((build, report))
}
