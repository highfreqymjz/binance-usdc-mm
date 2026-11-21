mod witness;
use super::*;
use crate::learning_store::CoreWatermark;
use mm_core::{
    joint::{
        belief_qvi::{JointCommandIdentity, JointOrderBinding, JointOrderIdentity},
        parametric::TemplateAction,
        qvi_runtime::action_outcome::ActionOrderForecast,
    },
    learning::FrozenPredictor,
};
pub use witness::ObservedPostOutcome;

#[derive(Debug, Serialize)]
pub struct ForecastCoverage {
    pub format: &'static str,
    pub forecast_cut: CoreWatermark,
    pub evidence_cut: CoreWatermark,
    pub forecast_core_sequence: u64,
    pub forecast_clock_ns: u64,
    pub horizon_ns: u64,
    pub action_id: String,
    pub contract_sha256: String,
    pub source_artifact_sha256: String,
    pub source_mode: usize,
    pub template_sha256: Option<String>,
    pub cohort_sha256: Option<String>,
    /// Support for the actual current posterior.
    pub mature_fill_support: FillSupport,
    pub cohort_fill_support: FillSupport,
    /// Proposals with a matching mature, positive factual endpoint at this horizon.
    pub own_sample_decision_wal_sequences: Vec<u64>,
    /// Factual matched-cohort executions with a separately timestamped public mark.
    pub observed_post_outcomes: Vec<ObservedPostOutcome>,
    /// Broader exact-support groups, including attempts, unsent and censored endpoints.
    pub family_groups: Vec<Group>,
}

// A descriptive cohort of immediately attempted single Posts. Fresh absolute
// order IDs are local to each proposal. Generation, price, side and lots stay
// in the key. The state projection and account/mandate identities are exact.
fn cohort(
    p: &FrozenPredictor,
    family: (&str, &str, usize, &str, &str),
    horizon: u64,
    generation: u64,
    side: i8,
    price_atoms: i64,
    lots: i64,
) -> Result<String> {
    controller::fingerprint(&(
        "forecast-single-post-cohort-v1",
        family,
        horizon,
        (generation, side, price_atoms, lots),
        (
            &p.model_version,
            &p.value_sha256,
            &p.terminal_contract_sha256,
            &p.flow_id,
        ),
        (
            &p.information,
            &p.risk_resources,
            &p.account_state_sha256,
            &p.authorization_sha256,
            &p.adapter_binding,
        ),
    ))
}

// A single Post can add an order alongside multiple existing generations.
// Core binds the new generation's ID to the locally attempted Post command.
fn posted_order<'a>(
    attempts: &[JointCommandIdentity],
    orders: &'a [JointOrderBinding],
    side: i8,
) -> Option<(&'a OrderKey, i64)> {
    let [JointCommandIdentity::Canonical(command_id)] = attempts else {
        return None;
    };
    let mut matches = orders.iter().filter_map(|order| match &order.key {
        JointOrderIdentity::Canonical(key) if key.id == *command_id => Some((order, key)),
        _ => None,
    });
    let (order, key) = matches.next()?;
    (matches.next().is_none() && order.side == side).then_some((key, order.price_atoms?))
}

fn check_cut_order(evidence: &CoreWatermark, forecast: &CoreWatermark) -> Result<()> {
    if evidence.sequence == 0
        || evidence.sequence > forecast.sequence
        || mm_core::journal::parse_hex(&evidence.chain_hash).is_none()
        || mm_core::journal::parse_hex(&forecast.chain_hash).is_none()
        || evidence.sequence == forecast.sequence && evidence.chain_hash != forecast.chain_hash
    {
        return Err(
            "P2 evidence cut is invalid, later than the forecast or on another chain".into(),
        );
    }
    Ok(())
}

fn verify_prefixes(
    core_wal: &Path,
    maximum_record_bytes: usize,
    evidence_cut: &CoreWatermark,
    forecast_cut: &CoreWatermark,
) -> Result<()> {
    check_cut_order(evidence_cut, forecast_cut)?;
    // Requiring both hashes on a single validated chain rules out two archives
    // with the same ordinal, and permits retained history before the forecast.
    let mut reader = Journal::reader(core_wal, maximum_record_bytes)?;
    loop {
        let record = reader.next().ok_or("forecast cut missing from WAL")??;
        for cut in [evidence_cut, forecast_cut] {
            if record.sequence == cut.sequence
                && mm_core::journal::hex(&reader.head().1) != cut.chain_hash
            {
                return Err("P2 forecast/evidence WAL prefix hash mismatch".into());
            }
        }
        if record.sequence == forecast_cut.sequence {
            break;
        }
    }
    Ok(())
}

/// Authenticated once per frozen cut and shared by all action rows.
pub struct ForecastHistory<'a> {
    dataset: &'a Dataset,
    core: &'a State,
    forecast_cut: CoreWatermark,
    evidence_cut: CoreWatermark,
    report: Report,
    clock_anchors: BTreeMap<u64, (mm_core::request_budget::TimeRange, String)>,
}

impl<'a> ForecastHistory<'a> {
    pub fn open(
        dataset: &'a Dataset,
        core: &'a State,
        core_wal: &Path,
        maximum_record_bytes: usize,
        forecast_cut: &CoreWatermark,
    ) -> Result<Self> {
        let evidence_cut = CoreWatermark {
            sequence: dataset.last_wal_sequence,
            chain_hash: dataset.wal_sha256.clone(),
        };
        if dataset.last_sequence > core.sequence {
            return Err("evidence extends beyond the forecast Core state".into());
        }
        let report = from_frozen(dataset)?;
        verify_prefixes(core_wal, maximum_record_bytes, &evidence_cut, forecast_cut)?;
        // Only record anchors for executions named in the supplied freeze. The rows
        // and booking sequences are authenticated below by canonical replay.
        let booking_sequences: BTreeSet<_> = dataset
            .observations
            .iter()
            .flat_map(|row| &row.fills)
            .filter_map(|f| f.booking.as_ref().map(|b| b.wal_sequence))
            .collect();
        let mut clock_anchors = BTreeMap::new();
        let (mut canonical, _) = export_through(
            core_wal,
            maximum_record_bytes,
            evidence_cut.sequence,
            mm_core::journal::parse_hex(&evidence_cut.chain_hash).ok_or("invalid evidence hash")?,
            dataset.maturity_ns,
            usize::MAX,
            |seq, before, event, _| {
                const CLOCK: &str = "/fapi/v1/time";
                if booking_sequences.contains(&seq)
                    && !before.authority_faults.contains_key(CLOCK)
                    && let Some(frame) = evidence_frame(event)
                    && let Some(anchor) = before.authority_sources.get(CLOCK)
                    && let Some(range) = anchor.request_accounting_range(frame.receive_ns)
                {
                    clock_anchors.insert(seq, (range, anchor.evidence_hash.clone()));
                }
                Ok(())
            },
        )?;
        if dataset.format == LEGACY {
            canonical.decision_scopes = None;
            for row in &mut canonical.observations {
                for fill in &mut row.fills {
                    fill.booking = None;
                }
            }
        }
        let rows_hash = |d: &Dataset| {
            controller::fingerprint(&(
                d.last_sequence,
                d.last_clock_ns,
                &d.dispatch,
                &d.observations,
                &d.decision_scopes,
            ))
        };
        if rows_hash(&canonical)? != rows_hash(dataset)? {
            return Err("P2 evidence rows differ from canonical WAL replay".into());
        }
        drop(canonical);
        Ok(Self {
            dataset,
            core,
            forecast_cut: forecast_cut.clone(),
            evidence_cut,
            report,
            clock_anchors,
        })
    }

    pub fn for_action(&self, forecast: &ActionOrderForecast) -> Result<ForecastCoverage> {
        let dataset = self.dataset;
        let core = self.core;
        let artifact = core
            .continuous
            .as_ref()
            .ok_or("forecast lacks installed release")?;
        if forecast.sequence != core.sequence
            || forecast.clock_ns != core.clock_ns
            || forecast.value_hash != artifact.value_hash()?
            || core.continuous_state.as_ref().map(|s| s.mode) != Some(forecast.source_mode)
            || forecast.horizon_ns == 0
        {
            return Err("forecast and evidence disagree with the supplied Core cut".into());
        }

        let contract_sha256 = controller::fingerprint(&core.config.contract)?;
        let source_artifact_sha256 = artifact.identity()?.0;
        let template = artifact.execution.as_ref().and_then(|e| {
            e.templates
                .iter()
                .find(|t| t.mode == forecast.source_mode && t.action_id == forecast.action_id)
        });
        let template_sha256 = template.map(controller::fingerprint).transpose()?;
        let mut result = ForecastCoverage {
            format: "p2-order-forecast-coverage-v2",
            forecast_cut: self.forecast_cut.clone(),
            evidence_cut: self.evidence_cut.clone(),
            forecast_core_sequence: core.sequence,
            forecast_clock_ns: core.clock_ns,
            horizon_ns: forecast.horizon_ns,
            action_id: forecast.action_id.clone(),
            contract_sha256,
            source_artifact_sha256,
            source_mode: forecast.source_mode,
            template_sha256,
            cohort_sha256: None,
            mature_fill_support: FillSupport::Unidentified,
            cohort_fill_support: FillSupport::Unidentified,
            own_sample_decision_wal_sequences: vec![],
            observed_post_outcomes: vec![],
            family_groups: vec![],
        };
        let Some(template_hash) = result.template_sha256.as_deref() else {
            return Ok(result);
        };
        if forecast.horizon_ns != self.report.maturity_ns {
            return Ok(result);
        }
        let family = (
            result.contract_sha256.as_str(),
            result.source_artifact_sha256.as_str(),
            forecast.source_mode,
            forecast.action_id.as_str(),
            template_hash,
        );
        result.family_groups = self
            .report
            .groups
            .iter()
            .filter(|g| g.key.family() == family)
            .cloned()
            .collect();
        if result
            .family_groups
            .iter()
            .any(|g| g.counts.direct_mature_fill_decisions > 0)
        {
            result.mature_fill_support = FillSupport::ExtrapolationRequired;
            result.cohort_fill_support = FillSupport::ExtrapolationRequired;
        }
        let Some([command]) = template.map(|t| t.commands.as_slice()) else {
            return Ok(result);
        };
        let TemplateAction::Post { side, lots, .. } = command.action else {
            return Ok(result);
        };
        let Some((key, price)) =
            posted_order(&forecast.assumed_attempts, &forecast.outcome.orders, side)
        else {
            return Ok(result);
        };
        if !command.after_ack.is_empty() {
            return Ok(result);
        }
        let Some(prior) = mm_core::learning::frozen_predictor(core)? else {
            return Ok(result);
        };
        let target = cohort(
            &prior,
            family,
            forecast.horizon_ns,
            key.generation,
            side,
            price,
            lots,
        )?;
        let endpoints: BTreeMap<_, _> = dataset
            .dispatch
            .iter()
            .map(|d| ((d.decision.wal_sequence, d.command.id), d))
            .collect();
        for row in &dataset.observations {
            if (
                row.contract_sha256.as_str(),
                row.source_artifact_sha256.as_str(),
                row.mode,
                row.action_id.as_str(),
                row.template_sha256.as_str(),
            ) != family
            {
                continue;
            }
            let ([command_id], Some(p)) = (
                row.command_ids.as_slice(),
                row.pre_action_predictor.as_ref(),
            ) else {
                continue;
            };
            let d = endpoints[&(row.proposal_wal_sequence, *command_id)];
            let Action::Post {
                key,
                side,
                price: ticks,
                lots,
            } = &d.command.action
            else {
                continue;
            };
            let atoms = ticks
                .checked_mul(core.config.contract.units().tick)
                .ok_or("Post price conversion overflow")?;
            let deadline = row
                .decision_ns
                .checked_add(forecast.horizon_ns)
                .ok_or("forecast horizon overflow")?;
            if d.outcome == dispatch::Outcome::DurableAttempt
                && d.endpoint.clock_ns == row.decision_ns
                && cohort(
                    p,
                    family,
                    forecast.horizon_ns,
                    key.generation,
                    *side,
                    atoms,
                    *lots,
                )? == target
                && let Some(mut witness) = witness::observed_post_outcome(
                    row,
                    *command_id,
                    key.id,
                    *side,
                    deadline,
                    core.config.contract.units().tick,
                    &prior,
                    p,
                )?
            {
                for leg in &mut witness.notified_legs {
                    if let Some((range, hash)) = leg
                        .booking_wal_sequence
                        .and_then(|s| self.clock_anchors.get(&s))
                    {
                        leg.receipt_server_ms = Some(*range);
                        leg.clock_evidence_sha256 = Some(hash.clone());
                    }
                }
                if witness.same_predictive_state {
                    result
                        .own_sample_decision_wal_sequences
                        .push(row.proposal_wal_sequence);
                    result.mature_fill_support = FillSupport::OwnSample;
                }
                result.observed_post_outcomes.push(witness);
                result.cohort_fill_support = FillSupport::OwnSample;
            }
        }
        result.cohort_sha256 = Some(target);
        Ok(result)
    }
}

pub fn for_order_forecast(
    dataset: &Dataset,
    core: &State,
    forecast: &ActionOrderForecast,
    core_wal: &Path,
    maximum_record_bytes: usize,
    forecast_cut: &CoreWatermark,
) -> Result<ForecastCoverage> {
    ForecastHistory::open(dataset, core, core_wal, maximum_record_bytes, forecast_cut)?
        .for_action(forecast)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn add_to_partial_book_selects_only_the_attempted_post() {
        let bind = |id, generation| JointOrderBinding {
            key: JointOrderIdentity::Canonical(OrderKey { id, generation }),
            side: 1,
            price_atoms: Some(100),
        };
        let attempt = [JointCommandIdentity::Canonical(9)];
        let mut book = vec![bind(7, 2), bind(9, 4)];
        assert_eq!(
            posted_order(&attempt, &book, 1),
            Some((
                &OrderKey {
                    id: 9,
                    generation: 4
                },
                100
            ))
        );
        assert!(posted_order(&attempt, &book, -1).is_none());
        book.push(bind(9, 3));
        assert!(posted_order(&attempt, &book, 1).is_none());
    }
    #[test]
    fn verifies_earlier_cut_on_same_wal_and_refuses_future_sibling_or_missing() {
        let dir = std::env::temp_dir().join(format!(
            "p2-forecast-prefix-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("core.wal");
        let mut journal = Journal::create(&path, 65536).unwrap();
        let mut append = |value| {
            let sequence = journal.append(&value).unwrap();
            CoreWatermark {
                sequence,
                chain_hash: mm_core::journal::hex(&journal.head().1),
            }
        };
        let first = append(10);
        let second = append(20);
        drop(journal);
        verify_prefixes(&path, 65536, &first, &first).unwrap();
        verify_prefixes(&path, 65536, &first, &second).unwrap();
        assert!(verify_prefixes(&path, 65536, &second, &first).is_err());
        let sibling = CoreWatermark {
            sequence: first.sequence,
            chain_hash: "0".repeat(64),
        };
        assert!(verify_prefixes(&path, 65536, &sibling, &second).is_err());
        let missing = CoreWatermark {
            sequence: second.sequence + 1,
            chain_hash: second.chain_hash,
        };
        assert!(verify_prefixes(&path, 65536, &first, &missing).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
