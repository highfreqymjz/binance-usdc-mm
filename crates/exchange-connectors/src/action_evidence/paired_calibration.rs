//! Bounded, selection-robust calibration of a frozen wealth comparison.
use super::{Dataset, FrozenPair, QualificationPlan, Result, SettledCycleOutcome, UnsettledPair};
use mm_core::joint::{
    controller::fingerprint,
    qvi::cell_enclosure::Interval,
    qvi_runtime::{ActionEvidenceSummary, Artifact, PairedWealthEvidence},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalCut {
    pub path: std::path::PathBuf,
    pub maximum_record_bytes: usize,
}

/// Recompute the qualifying observations from Core, not from editable
/// labels in the exported JSON. Replay is read-only at the committed cut.
pub(crate) fn replay_source(wal: &WalCut, dataset: &Dataset) -> Result<Dataset> {
    if !(1..=256 * 1024 * 1024).contains(&wal.maximum_record_bytes) {
        return Err("invalid paired source WAL record limit".into());
    }
    let head = mm_core::journal::parse_hex(&dataset.wal_sha256)
        .ok_or("invalid paired source WAL digest")?;
    let (replayed, _) = super::export_through(
        &wal.path,
        wal.maximum_record_bytes,
        dataset.last_wal_sequence,
        head,
        dataset.maturity_ns,
        usize::MAX,
        |_, _, _, _| Ok(()),
    )?;
    if fingerprint(&(
        &replayed.settled_cycles,
        &replayed.unsettled_pairs,
        replayed.last_clock_ns,
    ))? != fingerprint(&(
        &dataset.settled_cycles,
        &dataset.unsettled_pairs,
        dataset.last_clock_ns,
    ))? {
        return Err("paired wealth evidence disagrees with the committed WAL cut".into());
    }
    Ok(replayed)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePolicy {
    pub artifact_sha256: String,
    pub policy_sha256: String,
    pub disposal_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub target_policy_sha256: String,
    pub mode: usize,
    pub baseline: String,
    pub candidate: String,
    pub coordinates: Vec<Interval>,
    pub sources: Vec<SourcePolicy>,
    pub holdout_from_ns: u64,
    /// Independently established support, in settlement currency units.
    /// Covers failed exits, overrides, censored cycles and unselected arms.
    pub candidate_outcome: Interval,
    pub baseline_outcome: Interval,
    /// Complete model payoff range in the representation transport theorem,
    /// including escaped states of the target and declared source policies.
    pub model_difference: Interval,
    /// Independently established simultaneous bound on the target conditional
    /// mean residual minus the finite, frozen source cohort's mean residual.
    /// This must include finite-sample uncertainty and the transition to this
    /// T/g, dispatch, posterior, risk resources, clocks, and live selection.
    /// No independence, randomization or statistical confidence is inferred
    /// from the number of WAL records alone.
    pub transfer: Interval,
    /// Content identity of the independently reviewed support and transfer
    /// argument. The numerical result is conditional on that argument.
    pub assumptions_sha256: String,
}

fn source_matches(
    plan: &Plan,
    contract: &str,
    artifact: &str,
    disposal: &str,
    pair: &FrozenPair,
) -> bool {
    pair.contract_sha256 == contract
        && pair.mode == plan.mode
        && pair.baseline == plan.baseline
        && pair.coordinates.len() == plan.coordinates.len()
        && pair
            .coordinates
            .iter()
            .zip(&plan.coordinates)
            .all(|(x, domain)| domain.lower <= *x && *x <= domain.upper)
        && plan.sources.iter().any(|source| {
            source.artifact_sha256 == artifact
                && source.policy_sha256 == pair.policy_sha256
                && source.disposal_sha256 == disposal
        })
        && (pair.forecasts.contains_key(&plan.candidate)
            || pair.represented_forecasts.contains_key(&plan.candidate))
}

fn observed(row: &SettledCycleOutcome, scale: Interval) -> Result<Interval> {
    let atoms = row
        .observed_marked_wealth_change_atoms
        .unwrap_or(row.observed_trading_cash_change_atoms) as f64;
    Interval {
        lower: atoms.next_down(),
        upper: atoms.next_up(),
    }
    .add(Interval {
        lower: -1.0,
        upper: 1.0,
    })?
    .div_positive(scale)
}

/// Calculate one correction interval against the exact retained WAL cut.
/// Choose rows by predecision scope and clock, prior to inspecting outcomes.
/// Imputation ranges over every unobserved potential outcome, regardless of
/// the assignment rule. Intersecting a factual atom interval with its declared
/// support accounts for ledger and floating-point rounding.
fn correction(
    plan: &Plan,
    qualification: &QualificationPlan,
    dataset: &Dataset,
    contract: &str,
    decimals: u8,
) -> Result<(Interval, u64, u64)> {
    let units = 10u64
        .checked_pow(u32::from(decimals))
        .ok_or("invalid settlement scale")?;
    let rounded = units as f64;
    let scale = Interval {
        lower: rounded.next_down(),
        upper: rounded.next_up(),
    };
    let stand_in = plan.candidate_outcome.sub(plan.baseline_outcome)?;
    let mut sum = Interval::point(0.0);
    let mut train = 0u64;
    let mut holdout = 0u64;
    let mut observed_candidate = 0u64;
    let mut observed_baseline = 0u64;
    let mut freshest = 0u64;
    let mut take = |pair: &FrozenPair,
                    decision_ns: u64,
                    terminal_ns: u64,
                    row: Option<&SettledCycleOutcome>|
     -> Result<()> {
        let arm = if pair.selected == plan.candidate {
            Some(true)
        } else if pair.selected == plan.baseline {
            Some(false)
        } else {
            None
        };
        let factual = row.filter(|row| {
            row.root_commands == row.attempted_root_commands
                && !row.used_unbound_exit
                && arm.is_some()
        });
        if decision_ns < plan.holdout_from_ns {
            if factual.is_some_and(|row| row.reconciliation_ns < plan.holdout_from_ns) {
                train += 1;
            }
            return Ok(());
        }
        if terminal_ns >= qualification.valid_from_ns {
            return Err("held-out cycle T must precede the target qualification window".into());
        }
        let forecast = match pair.forecasts.get(&plan.candidate) {
            Some(bound) => *bound,
            None => {
                let (budget, represented) = pair
                    .posterior_budget
                    .zip(pair.represented_forecasts.get(&plan.candidate))
                    .ok_or("held-out comparison lacks a frozen posterior error budget")?;
                budget.transport_value(*represented, plan.model_difference)?
            }
        };
        if forecast.lower < plan.model_difference.lower
            || forecast.upper > plan.model_difference.upper
        {
            return Err("held-out forecasts exceed the predeclared uniform model range".into());
        }
        let sample = if let Some(row) = factual {
            if row.money_decimals != decimals {
                return Err("paired calibration changes settlement units".into());
            }
            freshest = freshest.max(row.reconciliation_ns);
            let candidate = arm == Some(true);
            let support = if candidate {
                plan.candidate_outcome
            } else {
                plan.baseline_outcome
            };
            let interval = observed(row, scale)?;
            let wealth = Interval {
                lower: interval.lower.max(support.lower),
                upper: interval.upper.min(support.upper),
            };
            wealth
                .validate()
                .map_err(|_| "factual wealth contradicts declared support")?;
            if candidate {
                observed_candidate += 1;
                wealth.sub(plan.baseline_outcome)?
            } else {
                observed_baseline += 1;
                plan.candidate_outcome.sub(wealth)?
            }
        } else {
            stand_in
        };
        sum = sum.add(sample.sub(forecast)?)?;
        holdout += 1;
        Ok(())
    };
    for row in &dataset.settled_cycles {
        if let Some(pair) = &row.frozen_pair
            && source_matches(
                plan,
                contract,
                &row.artifact_sha256,
                &row.exit_policy_sha256,
                pair,
            )
        {
            take(pair, row.decision_ns, row.terminal_ns, Some(row))?;
        }
    }
    for UnsettledPair {
        frozen_pair,
        artifact_sha256,
        exit_policy_sha256,
        decision_ns,
        terminal_ns,
        ..
    } in &dataset.unsettled_pairs
    {
        if source_matches(
            plan,
            contract,
            artifact_sha256,
            exit_policy_sha256,
            frozen_pair,
        ) {
            take(frozen_pair, *decision_ns, *terminal_ns, None)?;
        }
    }
    if train < qualification.minimum_train_samples
        || holdout < qualification.minimum_holdout_samples
        || observed_candidate == 0
        || observed_baseline == 0
        || qualification.valid_from_ns.saturating_sub(freshest)
            > qualification.maximum_evidence_age_ns
    {
        return Err(
            "paired calibration lacks mature, fresh pre-freeze and held-out observed arms".into(),
        );
    }
    if holdout > (1u64 << 53) {
        return Err("paired holdout count exceeds exact arithmetic".into());
    }
    let error = sum
        .div_positive(Interval::point(holdout as f64))?
        .add(plan.transfer)?;
    Ok((error, train, holdout))
}

fn base_action(id: &str) -> Result<&str> {
    if let Some((base, index)) = id.split_once("@review:") {
        if !index
            .parse::<usize>()
            .is_ok_and(|index| (1..=64).contains(&index))
        {
            return Err("invalid paired calibration review id".into());
        }
        return Ok(base);
    }
    Ok(id)
}

pub(crate) fn qualify(
    plans: &[Plan],
    qualification: &QualificationPlan,
    dataset: &Dataset,
    artifact: &Artifact,
    contract: &str,
    decimals: u8,
) -> Result<Vec<ActionEvidenceSummary>> {
    let valid_hash = |hash: &str| mm_core::journal::parse_hex(hash).is_some();
    let policy = artifact.paired_policy_identity()?;
    let execution = artifact
        .execution
        .as_ref()
        .ok_or("paired calibration requires an execution catalog")?;
    let mut summaries = BTreeMap::<(usize, &str), ActionEvidenceSummary>::new();
    for plan in plans {
        if plan.target_policy_sha256 != policy
            || !valid_hash(&plan.assumptions_sha256)
            || plan.holdout_from_ns == 0
            || plan.holdout_from_ns >= qualification.valid_from_ns
            || plan.candidate == plan.baseline
            || plan.baseline.is_empty()
            || dataset.last_clock_ns > qualification.valid_from_ns
            || qualification.valid_from_ns > artifact.model_deadline_ns(artifact.value_start()?)?
            || qualification.valid_until_ns < artifact.expires_ns
            || plan.sources.is_empty()
            || plan.sources.iter().any(|source| {
                [
                    &source.artifact_sha256,
                    &source.policy_sha256,
                    &source.disposal_sha256,
                ]
                .into_iter()
                .any(|hash| !valid_hash(hash))
            })
        {
            return Err("invalid held-out paired calibration scope".into());
        }
        for span in plan.coordinates.iter().chain([
            &plan.candidate_outcome,
            &plan.baseline_outcome,
            &plan.model_difference,
            &plan.transfer,
        ]) {
            span.validate()?;
        }
        if plan.coordinates.len() != artifact.model.dimension {
            return Err("paired calibration scope has the wrong coordinate dimension".into());
        }
        let action = base_action(&plan.candidate)?;
        let baseline_id = base_action(&plan.baseline)?;
        if artifact.adds_risk_offline(plan.mode, baseline_id)? {
            return Err("paired calibration baseline must not add risk".into());
        }
        if !artifact.adds_risk_offline(plan.mode, action)? {
            return Err(
                "paired calibration must target a released risk-increasing candidate".into(),
            );
        }
        let template = execution
            .templates
            .iter()
            .find(|row| row.mode == plan.mode && row.action_id == action)
            .ok_or("paired calibration target lacks its template")?;
        let template_sha256 = fingerprint(template)?;
        let (error, train, holdout) = correction(plan, qualification, dataset, contract, decimals)?;
        let summary =
            summaries
                .entry((plan.mode, action))
                .or_insert_with(|| ActionEvidenceSummary {
                    mode: plan.mode,
                    action_id: action.to_owned(),
                    template_sha256,
                    report_sha256: plan.assumptions_sha256.clone(),
                    valid_from_ns: qualification.valid_from_ns,
                    valid_until_ns: qualification.valid_until_ns,
                    comparisons: Vec::new(),
                });
        if summary.comparisons.iter().any(|row| {
            row.baseline == plan.baseline
                && row.candidate == plan.candidate
                && row
                    .coordinates
                    .iter()
                    .zip(&plan.coordinates)
                    .all(|(a, b)| a.lower <= b.upper && b.lower <= a.upper)
        }) {
            return Err("overlapping paired calibration domains for the same comparison".into());
        }
        summary.report_sha256 = fingerprint(&(
            "bounded-paired-calibration-v1",
            &summary.report_sha256,
            plan,
            &dataset.wal_sha256,
            dataset.last_wal_sequence,
            train,
            holdout,
            error,
        ))?;
        summary.comparisons.push(PairedWealthEvidence {
            policy_sha256: policy.clone(),
            baseline: plan.baseline.clone(),
            candidate: plan.candidate.clone(),
            coordinates: plan.coordinates.clone(),
            payoff_range: plan.model_difference,
            calibration_error: Some(error),
            path_risk: None,
        });
    }
    Ok(summaries.into_values().collect())
}
