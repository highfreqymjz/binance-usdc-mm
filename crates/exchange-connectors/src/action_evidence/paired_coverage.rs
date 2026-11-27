//! Cohort coverage from frozen Core decisions, without counterfactual fills.
use super::{Dataset, FrozenPair, InitialExposure, QualificationPlan, Result};
use mm_core::joint::qvi::cell_enclosure::Interval;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub contract_sha256: String,
    pub artifact_sha256: String,
    pub policy_sha256: String,
    pub disposal_sha256: String,
    pub mode: usize,
    pub terminal_ns: u64,
    pub baseline: String,
    pub candidate: String,
    #[serde(default)]
    pub coordinates_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_exposure: Option<ExposureClass>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposureClass {
    pub position_atoms: i64,
    pub open_orders: usize,
    pub unresolved_commands: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub observed_candidate: u64,
    pub observed_baseline: u64,
    pub selected_candidate_without_complete_attempt: u64,
    pub selected_baseline_without_complete_attempt: u64,
    pub selected_other: u64,
    pub unsettled: u64,
    pub protection_overrides: u64,
    pub missing_exact_wealth: u64,
    #[serde(default)]
    pub represented_forecasts: u64,
    #[serde(default)]
    pub transported_forecasts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub key: Key,
    #[serde(default)]
    pub coordinates: Vec<f64>,
    pub counts: Counts,
    pub candidate_cash: Option<ObservedCash>,
    pub baseline_cash: Option<ObservedCash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_marked_wealth: Option<ObservedCash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_marked_wealth: Option<ObservedCash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Frozen prediction in whole settlement currency units.
    pub forecast: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Represented-posterior prediction in whole settlement currency units.
    pub represented_forecast: Option<Interval>,
    /// Cross-arm observed range, in money atoms. This describes the sampled
    /// outcomes only; the unsampled and censored tails are not bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_difference_atoms: Option<Interval>,
    /// Difference of the observed hull and the frozen transported forecast
    /// hull. Selection and causal attribution are separate obligations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_forecast_discrepancy_atoms: Option<Interval>,
    /// Sampled actual minus represented forward wealth per arm. Each
    /// discrepancy uses that cycle's frozen forecast and settled outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_wealth_discrepancy_atoms: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_wealth_discrepancy_atoms: Option<Interval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualification_gaps: Vec<QualificationGap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualificationGap {
    CandidateCoverage,
    BaselineCoverage,
    CensoredOrOverridden,
    ForecastCoverage,
    EvidenceAge,
    OutOfTimeSplit,
    CausalAssignment,
    TransferToCurrentMandate,
    CompletePayoffRange,
    IndependentPathRisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedCash {
    pub money_decimals: u8,
    pub minimum_atoms: i128,
    pub maximum_atoms: i128,
    pub latest_reconciliation_ns: u64,
}

impl ObservedCash {
    fn record(
        slot: &mut Option<Self>,
        decimals: u8,
        atoms: i128,
        exact_change: i128,
        mature_ns: u64,
    ) -> Result<Interval> {
        let booked_lower = atoms.checked_sub(1).ok_or("paired cash lower bound overflow")?;
        let booked_upper = atoms.checked_add(1).ok_or("paired cash upper bound overflow")?;
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(decimals)
            .ok_or("paired cash money unit finer than its residual unit")?;
        let factor = 10i128.pow(u32::from(scale));
        let lower = exact_change.div_euclid(factor);
        let upper = lower + i128::from(exact_change.rem_euclid(factor) != 0);
        if lower < booked_lower || upper > booked_upper {
            return Err("exact paired cash disagrees with its booked change".into());
        }
        if let Some(cash) = slot {
            if cash.money_decimals != decimals {
                return Err("paired cycle cohort uses inconsistent cash units".into());
            }
            cash.minimum_atoms = cash.minimum_atoms.min(lower);
            cash.maximum_atoms = cash.maximum_atoms.max(upper);
            cash.latest_reconciliation_ns = cash.latest_reconciliation_ns.max(mature_ns);
        } else {
            *slot = Some(Self {
                money_decimals: decimals,
                minimum_atoms: lower,
                maximum_atoms: upper,
                latest_reconciliation_ns: mature_ns,
            });
        }
        atom_interval(lower, upper)
    }

    fn interval(&self) -> Result<Interval> {
        atom_interval(self.minimum_atoms, self.maximum_atoms)
    }
}

fn atom_interval(lower: i128, upper: i128) -> Result<Interval> {
    let bounds = Interval {
        lower: (lower as f64).next_down(),
        upper: (upper as f64).next_up(),
    };
    bounds.validate()?;
    Ok(bounds)
}

#[derive(Default)]
struct Totals {
    coordinates: Vec<f64>,
    counts: Counts,
    candidate_cash: Option<ObservedCash>,
    baseline_cash: Option<ObservedCash>,
    candidate_marked_wealth: Option<ObservedCash>,
    baseline_marked_wealth: Option<ObservedCash>,
    forecast: Option<Interval>,
    represented_forecast: Option<Interval>,
    candidate_wealth_discrepancy: Option<Interval>,
    baseline_wealth_discrepancy: Option<Interval>,
}

fn hull(slot: &mut Option<Interval>, value: Interval) -> Result<()> {
    value.validate()?;
    if let Some(current) = slot {
        current.lower = current.lower.min(value.lower);
        current.upper = current.upper.max(value.upper);
    } else {
        *slot = Some(value);
    }
    Ok(())
}

fn record_forward_wealth(
    pair: &FrozenPair,
    row: &super::SettledCycleOutcome,
    cash: &mut Option<ObservedCash>,
    marked_wealth: &mut Option<ObservedCash>,
    discrepancy: &mut Option<Interval>,
) -> Result<bool> {
    let (slot, atoms, exact) = match row.observed_marked_wealth_change_atoms {
        Some(atoms) => (marked_wealth, atoms, row.exact_marked_wealth_change),
        None => (cash, row.observed_trading_cash_change_atoms, row.exact_trading_cash_change),
    };
    let Some(exact) = exact else {
        return Ok(false);
    };
    let observed = ObservedCash::record(slot, row.money_decimals, atoms, exact, row.reconciliation_ns)?;
    if let Some(forecast) = pair.represented_wealth_change_forecasts.get(&pair.selected) {
        let atoms_per_unit = Interval::point(10_f64.powi(i32::from(row.money_decimals)));
        hull(discrepancy, observed.sub(forecast.mul(atoms_per_unit)?)?)?;
    }
    Ok(true)
}

pub(crate) fn summarize(dataset: &Dataset, plan: &QualificationPlan) -> Result<Vec<Group>> {
    let mut groups = BTreeMap::<Key, Totals>::new();
    let mut seen = BTreeSet::new();
    let mut add = |pair: &FrozenPair,
                   artifact: &str,
                   disposal: &str,
                   decision_sequence: u64,
                   end_sequence: u64,
                   decision_ns: u64,
                   terminal_ns: u64,
                   initial: Option<&InitialExposure>,
                   outcome: Option<&super::SettledCycleOutcome>|
     -> Result<()> {
        let sha256 = |text: &str| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit());
        let candidates: BTreeSet<String> = pair
            .forecasts
            .keys()
            .chain(pair.represented_forecasts.keys())
            .cloned()
            .collect();
        let coordinates_sha256 = mm_core::joint::controller::fingerprint(&pair.coordinates)?;
        let zero_baseline = [&pair.forecasts, &pair.represented_forecasts].iter().all(|forecasts| {
            forecasts.is_empty() || forecasts.get(&pair.baseline)
                .is_some_and(|delta| delta.lower == 0.0 && delta.upper == 0.0)
        });
        if decision_sequence == 0
            || decision_sequence > end_sequence
            || end_sequence > dataset.last_wal_sequence
            || decision_ns >= terminal_ns
            || !seen.insert(decision_sequence)
            || [artifact, disposal, &pair.contract_sha256, &pair.policy_sha256, &pair.proposal_sha256]
                .into_iter().any(|hash| !sha256(hash))
            || pair.coordinates.iter().any(|x| !x.is_finite())
            || candidates.len() < 2
            || !candidates.contains(&pair.selected)
            || !zero_baseline
            || initial.is_some_and(|initial| initial.mark_atoms <= 0 || initial.mark_receive_ns > decision_ns
                || initial.money_decimals > mm_core::RESIDUAL_DECIMALS
                || initial.open_orders.windows(2).any(|ids| ids[0] >= ids[1])
                || initial.unresolved_commands.windows(2).any(|ids| ids[0] >= ids[1]))
        {
            return Err("invalid frozen paired cycle scope".into());
        }
        for forecast in pair.forecasts.values()
            .chain(pair.represented_forecasts.values())
            .chain(pair.represented_wealth_change_forecasts.values())
        {
            forecast.validate()?;
        }
        for forecast in pair.represented_maker_forecasts.values() {
            forecast.validate()?;
            if forecast.upper < 0.0 {
                return Err("negative Maker notional forecast".into());
            }
        }
        for forecast in pair.represented_loss_touch_forecasts.values()
            .chain(pair.conditioned_loss_touch_forecasts.values())
        {
            forecast.validate()?;
            if forecast.lower < 0.0 || forecast.upper > 1.0 {
                return Err("maximum-loss touch forecast outside probability domain".into());
            }
        }
        if let Some(budget) = pair.posterior_budget {
            budget.normalizer.validate()?;
            if budget.normalizer.lower <= 0.0
                || !(0.0..=1.0).contains(&budget.posterior_tv_upper)
                || !(0.0..=1.0).contains(&budget.omitted_probability_upper)
            {
                return Err("invalid frozen paired posterior budget".into());
            }
        }
        for (action, conditioned) in &pair.conditioned_loss_touch_forecasts {
            let budget = pair.posterior_budget.ok_or("conditioned loss forecast lacks posterior budget")?;
            let represented = pair.represented_loss_touch_forecasts.get(action)
                .ok_or("conditioned loss forecast lacks represented forecast")?;
            let expected = budget.transport_probability(*represented)?;
            if conditioned.lower > expected.lower || conditioned.upper < expected.upper {
                return Err("conditioned loss forecast excludes transported probability".into());
            }
        }
        for candidate in &candidates {
            if candidate == &pair.baseline {
                continue;
            }
            let totals = groups.entry(Key {
                contract_sha256: pair.contract_sha256.clone(),
                artifact_sha256: artifact.to_owned(),
                policy_sha256: pair.policy_sha256.clone(),
                disposal_sha256: disposal.to_owned(),
                mode: pair.mode,
                terminal_ns,
                baseline: pair.baseline.clone(),
                candidate: candidate.clone(),
                coordinates_sha256: coordinates_sha256.clone(),
                initial_exposure: initial.map(|initial| ExposureClass {
                    position_atoms: initial.position_atoms,
                    open_orders: initial.open_orders.len(),
                    unresolved_commands: initial.unresolved_commands.len(),
                }),
            }).or_default();
            let counts = &mut totals.counts;
            if totals.coordinates.is_empty() {
                totals.coordinates = pair.coordinates.clone();
            } else if totals.coordinates != pair.coordinates {
                return Err("paired cohort coordinate identity collision".into());
            }
            counts.represented_forecasts += u64::from(pair.represented_forecasts.contains_key(candidate));
            counts.transported_forecasts += u64::from(pair.forecasts.contains_key(candidate));
            if let Some(forecast) = pair.forecasts.get(candidate) {
                hull(&mut totals.forecast, *forecast)?;
            }
            if let Some(forecast) = pair.represented_forecasts.get(candidate) {
                hull(&mut totals.represented_forecast, *forecast)?;
            }
            match outcome {
                None => counts.unsettled += 1,
                Some(row) if row.used_unbound_exit => counts.protection_overrides += 1,
                Some(row) if &pair.selected == candidate => {
                    if row.root_commands == row.attempted_root_commands {
                        let recorded = record_forward_wealth(pair, row, &mut totals.candidate_cash,
                            &mut totals.candidate_marked_wealth, &mut totals.candidate_wealth_discrepancy)?;
                        counts.observed_candidate += u64::from(recorded);
                        counts.missing_exact_wealth += u64::from(!recorded);
                    } else {
                        counts.selected_candidate_without_complete_attempt += 1;
                    }
                }
                Some(row) if pair.selected == pair.baseline => {
                    if row.root_commands == row.attempted_root_commands {
                        let recorded = record_forward_wealth(pair, row, &mut totals.baseline_cash,
                            &mut totals.baseline_marked_wealth, &mut totals.baseline_wealth_discrepancy)?;
                        counts.observed_baseline += u64::from(recorded);
                        counts.missing_exact_wealth += u64::from(!recorded);
                    } else {
                        counts.selected_baseline_without_complete_attempt += 1;
                    }
                }
                Some(_) => counts.selected_other += 1,
            }
        }
        Ok(())
    };
    for outcome in &dataset.settled_cycles {
        if let Some(pair) = &outcome.frozen_pair {
            if outcome.reconciliation_ns < outcome.terminal_ns
                || outcome.reconciliation_ns > dataset.last_clock_ns
                || outcome.money_decimals > mm_core::RESIDUAL_DECIMALS
                || outcome.observed_maker_notional_atoms < 0
                || outcome.possible_external_maker_notional_atoms < outcome.observed_maker_notional_atoms
                || pair.selected != outcome.action_id
                || outcome.initial_exposure.is_some() != outcome.observed_marked_wealth_change_atoms.is_some()
                || outcome.exact_marked_wealth_change.is_some()
                    != outcome.initial_exposure.as_ref().is_some_and(|initial| initial.exact_marked_trading_wealth.is_some())
                || outcome.initial_exposure.as_ref().is_some_and(|initial| initial.money_decimals != outcome.money_decimals)
                || outcome.root_commands.windows(2).any(|ids| ids[0] >= ids[1])
                || outcome.attempted_root_commands.windows(2).any(|ids| ids[0] >= ids[1])
                || outcome.attempted_root_commands.iter().any(|id| !outcome.root_commands.contains(id))
            {
                return Err("invalid reconciled paired cycle outcome".into());
            }
            add(pair, &outcome.artifact_sha256, &outcome.exit_policy_sha256,
                outcome.decision_wal_sequence, outcome.reconciliation_wal_sequence,
                outcome.decision_ns, outcome.terminal_ns,
                outcome.initial_exposure.as_ref(), Some(outcome))?;
        }
    }
    for outcome in &dataset.unsettled_pairs {
        add(&outcome.frozen_pair, &outcome.artifact_sha256, &outcome.exit_policy_sha256,
            outcome.decision_wal_sequence, outcome.cut_wal_sequence,
            outcome.decision_ns, outcome.terminal_ns, outcome.initial_exposure.as_ref(), None)?;
    }
    groups.into_iter().map(|(key, totals)| {
        let arms = if key.initial_exposure.is_some() {
            totals.candidate_marked_wealth.as_ref().zip(totals.baseline_marked_wealth.as_ref())
        } else {
            totals.candidate_cash.as_ref().zip(totals.baseline_cash.as_ref())
        };
        let (observed_difference_atoms, observed_forecast_discrepancy_atoms) = if let Some((candidate, baseline)) = arms {
            if candidate.money_decimals != baseline.money_decimals {
                return Err("paired cycle arms use inconsistent cash units".into());
            }
            let observed = candidate.interval()?.sub(baseline.interval()?)?;
            let atoms_per_unit = Interval::point(10i128.pow(u32::from(candidate.money_decimals)) as f64);
            let discrepancy = totals.forecast.map(|forecast| {
                observed.sub(forecast.mul(atoms_per_unit)?)
            }).transpose()?;
            (Some(observed), discrepancy)
        } else {
            (None, None)
        };
        let counts = &totals.counts;
        let required = plan.minimum_train_samples.saturating_add(plan.minimum_holdout_samples);
        use QualificationGap::*;
        let mut gaps = Vec::new();
        if counts.observed_candidate < required {
            gaps.push(CandidateCoverage);
        }
        if counts.observed_baseline < required {
            gaps.push(BaselineCoverage);
        }
        if counts.unsettled > 0 || counts.protection_overrides > 0 || counts.selected_other > 0
            || counts.missing_exact_wealth > 0
            || counts.selected_candidate_without_complete_attempt > 0
            || counts.selected_baseline_without_complete_attempt > 0
        {
            gaps.push(CensoredOrOverridden);
        }
        if totals.forecast.is_none() || totals.represented_forecast.is_none() {
            gaps.push(ForecastCoverage);
        }
        if arms.is_none_or(|(candidate, baseline)| [candidate, baseline].into_iter().any(|arm| {
            let mature = arm.latest_reconciliation_ns;
            mature > plan.valid_from_ns || plan.valid_from_ns - mature > plan.maximum_evidence_age_ns
        })) {
            gaps.push(EvidenceAge);
        }
        // All decisions in this exact-T cohort precede T and all labels
        // mature after T. Training labels cannot precede holdout decisions.
        gaps.extend([
            OutOfTimeSplit, CausalAssignment, TransferToCurrentMandate,
            CompletePayoffRange, IndependentPathRisk,
        ]);
        Ok(Group {
            key,
            coordinates: totals.coordinates,
            counts: totals.counts,
            candidate_cash: totals.candidate_cash,
            baseline_cash: totals.baseline_cash,
            candidate_marked_wealth: totals.candidate_marked_wealth,
            baseline_marked_wealth: totals.baseline_marked_wealth,
            forecast: totals.forecast,
            represented_forecast: totals.represented_forecast,
            observed_difference_atoms,
            observed_forecast_discrepancy_atoms,
            candidate_wealth_discrepancy_atoms: totals.candidate_wealth_discrepancy,
            baseline_wealth_discrepancy_atoms: totals.baseline_wealth_discrepancy,
            qualification_gaps: gaps,
        })
    }).collect()
}
