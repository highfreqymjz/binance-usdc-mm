//! Calibrate the generated release against a common held-out window and attach
//! evidence from committed observations and own-order records.
use crate::Result;
use crate::training_export::Dataset;
use mm_core::{
    contracts::ReleaseBuild,
    joint::{
        fitting::DiffusionFit,
        hawkes::EventKind,
        numeric::FitOptions,
    },
};
use serde::{Deserialize, Serialize};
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
pub struct Plan {
    pub generate: crate::release_builder::Generator,
    pub execution_latency_seconds: f64,
    /// Real own-order evidence qualification. Public training data can fit
    /// market dynamics but can never satisfy this plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification: Option<crate::action_evidence::QualificationPlan>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationReport {
    /// Exact origin of split_time and every reported model timestamp.
    pub time_origin_ns: u64,
    pub dataset_sha256: String,
    pub plan_sha256: String,
    pub calibration_version: String,
    /// Model time (s) of the release window split. A committed public
    /// candidate carries the split of its own scoring evidence.
    pub split_time: f64,
    /// Diffusion of the official mark (ticks): the common factor of every
    /// live own order's edge.
    pub mark_diffusion: DiffusionFit,
    pub public_market: crate::model_lifecycle::public_learner::MarketCandidate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_evidence_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_scores: Vec<crate::action_evidence::Score>,
    pub caveats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2_evidence: Option<crate::action_evidence::coverage::Report>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paired_wealth_coverage: Vec<crate::action_evidence::paired_coverage::Group>,
}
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
pub(crate) fn timestamp_resolution_ns(times: &[u64]) -> Result<f64> {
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

pub(crate) fn finalize_report(
    plan: &Plan,
    mut report: CalibrationReport,
    action_evidence: Option<&crate::action_evidence::Dataset>,
) -> Result<(CalibrationReport, String)> {
    match (&plan.qualification, action_evidence) {
        (Some(qualification_plan), Some(evidence)) => {
            report.action_evidence_sha256 = Some(serialized_sha256(evidence)?);
            let (scores, coverage, paired) = crate::action_evidence::score_release(
                evidence,
                plan.generate.holdout_fraction,
                qualification_plan,
            )?;
            let contract_sha256 =
                mm_core::joint::controller::fingerprint(&plan.generate.contract)?;
            if paired.iter().any(|group| group.key.contract_sha256 != contract_sha256) {
                return Err("paired wealth evidence belongs to another contract identity".into());
            }
            if !paired.is_empty() {
                let overlap = paired.iter().filter(|group| {
                    group.counts.observed_candidate > 0 && group.counts.observed_baseline > 0
                }).count();
                report.caveats.push(format!(
                    "frozen paired wealth coverage: {overlap}/{} exact policy cohorts observed both arms; unresolved or overridden cycles are retained separately",
                    paired.len(),
                ));
                report.caveats.push(
                    "fixed-T cycle outcomes mature at or after T; live calibration needs identified assignment and validated transport from prior cycles to the current policy and T/g, including the unsampled payoff range"
                        .into(),
                );
            }
            report.paired_wealth_coverage = paired;
            report.action_scores = scores;
            if coverage.groups.iter().any(|group| group.key.contract_sha256 != contract_sha256) {
                return Err("own-order evidence belongs to another contract identity".into());
            }
            report.p2_evidence = Some(coverage);
            report.caveats.push(
                "real own-order scores have no durably bound evidence summary; they do not establish joint economic action qualification"
                    .into(),
            );
            report.caveats.push(
                "same-policy physical path risk through T/g is Unknown for Maker actions without an independently verified suffix"
                    .into(),
            );
        }
        (Some(_), None) => report.caveats.push(
            "qualification requested without causal own-order evidence; every risk action remains unsupported"
                .into(),
        ),
        (None, Some(_)) => {
            return Err("action evidence supplied without a qualification scoring plan".into())
        }
        (None, None) => {}
    }

    let digest = serialized_sha256(&report)?;
    report.calibration_version = format!(
        "builder-v23:dataset={}:plan={}:report={}",
        &report.dataset_sha256[..16],
        &report.plan_sha256[..16],
        &digest[..16],
    );
    Ok((report, digest))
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
    public_market: &crate::model_lifecycle::public_learner::MarketCandidate,
) -> Result<(ReleaseBuild, CalibrationReport)> {
    if dataset.format != crate::training_export::FORMAT
        || dataset_sha256.len() != 64
        || !dataset_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("expected an identified live-window calibration".into());
    }
    let (mut build, report, report_sha256) =
        crate::release_builder::calibrate(plan, dataset, dataset_sha256, evidence, public_market)?;
    let source_sha256 = mm_core::joint::controller::fingerprint(&(&dataset.inputs, public_market))?;
    build.qualifications = qualifications(
        &report,
        &report_sha256,
        &source_sha256,
        holdout_span(dataset, report.split_time)?,
    )?;
    Ok((build, report))
}

/// Model time (s) from the train/held-out split to the last record.
fn holdout_span(dataset: &Dataset, split: f64) -> Result<f64> {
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

/// Held-out qualification for the official-mark and public Hawkes fits.
fn qualifications(
    report: &CalibrationReport,
    report_sha256: &str,
    source_sha256: &str,
    holdout_seconds: f64,
) -> Result<Vec<mm_core::contracts::ComponentQualification>> {
    use mm_core::contracts::ComponentQualification;
    let mut out = Vec::new();
    let fit = &report.mark_diffusion;
    if let Some(score) = fit.holdout_log_likelihood.filter(|_| fit.holdout_increments > 0) {
        out.push(ComponentQualification {
            component: "market:diffusion:mark".into(),
            hawkes_parameters_sha256: None,
            dataset_sha256: report.dataset_sha256.clone(),
            plan_sha256: report.plan_sha256.clone(),
            report_sha256: report_sha256.into(),
            source_sha256: source_sha256.into(),
            holdout_seconds,
            holdout_rescaled_mean: None,
            split_time: report.split_time,
            holdout_samples: fit.holdout_increments as u64,
            holdout_log_likelihood: score,
            baseline: None,
            baseline_log_likelihood: None,
        });
    }
    {
        let candidate = &report.public_market;
        use crate::model_lifecycle::public_learner::CandidateEvidence;
        let (split_time, holdout_seconds, events, score, poisson, rescaling) =
            match (&candidate.evidence, &candidate.prospective) {
                (CandidateEvidence::Warmup {
                    split_time, holdout_exposure_seconds, holdout_events,
                    holdout_log_likelihood, holdout_poisson_log_likelihood,
                    holdout_rescaled_mean, holdout_rescaled_standard_error,
                    holdout_rescaled_samples, ..
                }, None) if *holdout_rescaled_samples >= 2 => (
                    *split_time, *holdout_exposure_seconds, *holdout_events as u64,
                    *holdout_log_likelihood, *holdout_poisson_log_likelihood,
                    Some((*holdout_rescaled_mean, *holdout_rescaled_standard_error)),
                ),
                (CandidateEvidence::Online { .. }, Some(score))
                    if score.rescaled_samples >= 2
                        && score.reference_log_likelihood.is_finite()
                        && score.candidate_log_likelihood > score.reference_log_likelihood => (
                    score.scoring_origin_time, score.exposure_seconds, score.events,
                    score.candidate_log_likelihood, score.poisson_log_likelihood, score.rescaled_mean,
                ),
                _ => return Err("public candidate lacks qualified scoring evidence".into()),
            };
        if !score.is_finite() || !poisson.is_finite() || score <= poisson {
            return Err("public candidate did not beat the frozen Poisson reference".into());
        }
        out.push(ComponentQualification {
            component: "market:hawkes".into(),
            hawkes_parameters_sha256: Some(candidate.parameters_sha256.clone()),
            dataset_sha256: report.dataset_sha256.clone(),
            plan_sha256: report.plan_sha256.clone(),
            report_sha256: report_sha256.into(),
            source_sha256: source_sha256.into(),
            holdout_seconds,
            holdout_rescaled_mean: rescaling,
            split_time,
            holdout_samples: events,
            holdout_log_likelihood: score,
            baseline: Some("poisson".into()),
            baseline_log_likelihood: Some(poisson),
        });
    }
    for q in &out {
        q.admit(&report.dataset_sha256)?;
    }
    Ok(out)
}
