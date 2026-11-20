//! Offline prequential score diagnostics on matched observation sequences.
//!
//! The only scores used are the `prediction_scored` records the installed
//! kernel emits (`mm_core::learning`). Matching log records alone does not
//! verify their Core WAL provenance, prospectively fixed models/split, or a
//! complete, common observation law. The nominal likelihood-ratio threshold
//! is descriptive until those conditions can be independently verified.
use crate::Result;
use mm_core::joint::belief_qvi::JointObservation;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read};
use std::path::Path;

#[derive(Debug, Clone)]
struct Scored {
    identity: String,
    sequence: u64,
    clock_ns: u64,
    kind: String,
    log_likelihood: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct KindSummary {
    pub observations: u64,
    pub log_likelihood_ratio: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub semantics: &'static str,
    pub split_ns: u64,
    pub alpha: f64,
    pub threshold: f64,
    pub training_observations: u64,
    pub holdout_observations: u64,
    /// Σ over held-out observations of ℓ_model − ℓ_baseline.
    pub holdout_log_likelihood_ratio: f64,
    /// Largest running sum in causal score order, not a verified test statistic.
    pub holdout_running_maximum: f64,
    pub crosses_nominal_threshold: bool,
    pub prospective_contract_verified: bool,
    /// Local log comparison does not authenticate live account or venue data.
    pub own_fill_qualification: &'static str,
    /// Never asserted by this log-only diagnostic.
    pub rejects_baseline: bool,
    pub by_kind: BTreeMap<String, KindSummary>,
    pub caveats: Vec<String>,
}

fn append_score(record: &Value, out: &mut Vec<Scored>, seen: &mut BTreeSet<String>) -> Result<()> {
    if record["kind"]
        .as_str()
        .ok_or("learning record without kind")?
        != "prediction_scored"
    {
        return Ok(());
    }
    if record["schema"].as_u64() != Some(1)
        || record["semantics"] != mm_core::learning::PREDICTION_SEMANTICS
    {
        return Err("unsupported prequential score schema or observation measure".into());
    }
    let sequence = record["seq"]
        .as_u64()
        .ok_or("scored record without sequence")?;
    let clock_ns = record["clock_ns"]
        .as_u64()
        .ok_or("scored record without clock")?;
    if record["before_sequence"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        != Some(sequence)
        || out
            .last()
            .is_some_and(|last| last.sequence >= sequence || last.clock_ns > clock_ns)
    {
        return Err("prequential scores are not in causal Core order".into());
    }
    let observation: mm_core::input::JointFrame =
        serde_json::from_value(record["observation"].clone())
            .map_err(|e| format!("invalid scored joint observation: {e}"))?;
    let frame: Option<mm_core::input::Frame> = serde_json::from_value(
        record
            .get("canonical_frame")
            .ok_or("scored record without canonical frame field")?
            .clone(),
    )
    .map_err(|e| format!("invalid scored canonical frame: {e}"))?;
    let identity = mm_core::joint::controller::fingerprint(&(&observation, &frame))?;
    if let (Some(id), Some(frame)) = (observation.observation.identity(), frame.as_ref()) {
        if id.source != format!("{}/{}", frame.run_id, frame.source)
            || id.epoch != frame.epoch
            || id.sequence != frame.sequence
            || id.receive_ns != frame.receive_ns
            || id.evidence_sha256 != frame.evidence_hash
        {
            return Err("scored observation and canonical frame identity differ".into());
        }
    }
    if record["observation_sha256"] != identity || !seen.insert(identity.clone()) {
        return Err("scored observation identity mismatch or duplicate".into());
    }
    let kind = match observation.observation {
        JointObservation::Public { .. } => "public_arrival",
        JointObservation::Private { .. } => "private_notification",
        JointObservation::Other { .. } => "other_arrival",
        JointObservation::NoMessage { .. } => "covered_no_message",
        JointObservation::Side { .. } => "received_side_evidence",
        JointObservation::Reconciliation { .. } => "exogenous_reconciliation",
    };
    if record["observation_kind"] != kind {
        return Err("scored observation kind does not match its payload".into());
    }
    let log_likelihood = record["log_likelihood"]
        .as_f64()
        .filter(|x| x.is_finite())
        .ok_or("scored record without finite log likelihood")?;
    out.push(Scored {
        identity,
        sequence,
        clock_ns,
        kind: kind.into(),
        log_likelihood,
    });
    Ok(())
}

fn read(path: &Path, maximum_bytes: u64) -> Result<Vec<Scored>> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > maximum_bytes {
        return Err(format!("{} exceeds the byte bound", path.display()));
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut batches = crate::learning_store::BatchReader::default();
    let mut reader = std::io::BufReader::new(file.take(maximum_bytes.saturating_add(1)));
    let mut line = String::new();
    let mut bytes = 0u64;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())? as u64;
        if n == 0 {
            break;
        }
        bytes += n;
        if bytes > maximum_bytes {
            return Err(format!("{} exceeds the byte bound", path.display()));
        }
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line)
            .map_err(|e| format!("invalid learning JSON in {}: {e}", path.display()))?;
        if value["kind"] == "core_batch" {
            for record in batches.records(value)? {
                append_score(&record, &mut out, &mut seen)?;
            }
        } else {
            append_score(&value, &mut out, &mut seen)?;
        }
    }
    Ok(out)
}

/// Compare the model lineage `model` with the baseline lineage `baseline`.
pub fn compare(
    model: &Path,
    baseline: &Path,
    split_ns: u64,
    alpha: f64,
    maximum_bytes: u64,
) -> Result<Comparison> {
    if !(alpha > 0.0 && alpha < 1.0) {
        return Err("alpha must lie in (0, 1)".into());
    }
    let model = read(model, maximum_bytes)?;
    let baseline = read(baseline, maximum_bytes)?;
    if model.len() != baseline.len() {
        return Err(
            "the lineages scored different observation sets; a prequential comparison needs the same real observations".into(),
        );
    }
    let mut training = 0u64;
    let mut holdout = 0u64;
    let mut sum = 0.0f64;
    let mut running_maximum = f64::NEG_INFINITY;
    let mut by_kind: BTreeMap<String, KindSummary> = BTreeMap::new();
    for (m, b) in model.into_iter().zip(baseline) {
        if m.identity != b.identity || m.clock_ns != b.clock_ns || m.kind != b.kind {
            return Err(
                "lineages differ in scored observation identity, order, time or kind".into(),
            );
        }
        if m.clock_ns < split_ns {
            training += 1;
            continue;
        }
        let difference = m.log_likelihood - b.log_likelihood;
        holdout += 1;
        sum += difference;
        running_maximum = running_maximum.max(sum);
        let entry = by_kind.entry(m.kind).or_insert(KindSummary {
            observations: 0,
            log_likelihood_ratio: 0.0,
        });
        entry.observations += 1;
        entry.log_likelihood_ratio += difference;
        if !sum.is_finite() || !entry.log_likelihood_ratio.is_finite() {
            return Err("prequential log likelihood ratio overflow".into());
        }
    }
    let threshold = -alpha.ln();
    let running_maximum = if holdout == 0 { 0.0 } else { running_maximum };
    Ok(Comparison {
        semantics: mm_core::learning::PREDICTION_SEMANTICS,
        split_ns,
        alpha,
        threshold,
        training_observations: training,
        holdout_observations: holdout,
        holdout_log_likelihood_ratio: sum,
        holdout_running_maximum: running_maximum,
        crosses_nominal_threshold: holdout > 0 && running_maximum >= threshold,
        prospective_contract_verified: false,
        own_fill_qualification: "Unknown: log comparison does not verify live own-order evidence",
        rejects_baseline: false,
        by_kind,
        caveats: vec![
            "Diagnostic only: raw scores do not verify Core WAL provenance, a prospective split, frozen model choices, or complete common likelihood coverage.".into(),
            "A nominal threshold crossing is not a baseline rejection; unscored observations and gaps are outside the comparison.".into(),
            "Public, private and reconciliation labels describe input payloads, not authenticated live own-order executions. Public scores and demo or simulated data cannot qualify own Fill.".into(),
            "no future loss bound or economic permission follows".into(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{
        input::{Frame, JointFrame},
        joint::controller::fingerprint,
    };
    use serde_json::json;
    use std::io::Write;

    fn score(sequence: u64, receive_ns: u64, log_likelihood: f64) -> Value {
        let observation = JointFrame {
            observation: JointObservation::NoMessage {
                receive_ns,
                coverage_complete: true,
            },
            flow_id: "wait".into(),
            support: mm_core::contracts::SupportDomain {
                minimum_spread_ticks: 1,
                maximum_spread_ticks: 1_000,
                maximum_order_lots: 100,
                maximum_inventory_lots: 1_000,
                minimum_reference: 1,
                maximum_reference: 1_000_000_000,
                minimum_official_mark: 1,
                maximum_official_mark: 1_000_000_000,
                max_step_seconds: 0.01,
                max_steps: 100,
                tolerance: 1e-6,
                maximum_money_projection_error: 1e-9,
            },
            maximum_market_age_ns: 1,
        };
        json!({"kind":"prediction_scored", "schema":1, "seq":sequence,
            "before_sequence":sequence - 1, "clock_ns":20,
            "semantics":mm_core::learning::PREDICTION_SEMANTICS,
            "observation_kind":"covered_no_message",
            "observation_sha256":fingerprint(&(&observation, None::<Frame>)).unwrap(),
            "observation":observation, "canonical_frame":null, "log_likelihood":log_likelihood})
    }

    fn log(rows: &[Value]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        for row in rows {
            writeln!(file, "{row}").unwrap();
        }
        file
    }

    fn batch(records: &[Value]) -> Value {
        use crate::learning_store::CoreWatermark;
        let from: Option<CoreWatermark> = None;
        let through = CoreWatermark {
            sequence: 3,
            chain_hash: "a".repeat(64),
        };
        let sha256 = fingerprint(&(&from, &through, records)).unwrap();
        json!({"kind":"core_batch","schema":1,"from":from,"through":through,"records":records,"sha256":sha256})
    }

    #[test]
    fn reads_all_batched_scores_without_hash_reordering_tied_clocks() {
        let mut rows = [score(2, 11, 0.0), score(3, 12, 0.0)];
        // Put the larger hash first. Its negative increment must be applied
        // before the positive increment (which alone would cross the threshold).
        rows.sort_by(|a, b| {
            b["observation_sha256"]
                .as_str()
                .cmp(&a["observation_sha256"].as_str())
        });
        for (offset, row) in rows.iter_mut().enumerate() {
            row["seq"] = json!(offset + 2);
            row["before_sequence"] = json!(offset + 1);
        }
        let baseline = log(&rows);
        rows[0]["log_likelihood"] = json!(-5.0);
        rows[1]["log_likelihood"] = json!(6.0);
        let model = log(&[batch(&rows)]);
        let result = compare(model.path(), baseline.path(), 20, 0.01, 4096).unwrap();
        assert_eq!(result.holdout_observations, 2);
        assert_eq!(result.holdout_running_maximum, 1.0);
        assert!(!result.crosses_nominal_threshold);
    }

    #[test]
    fn threshold_crossing_is_not_statistical_qualification() {
        let model = log(&[score(3, 11, 8.0)]);
        let baseline = log(&[score(2, 11, 0.0)]);
        let result = compare(model.path(), baseline.path(), 20, 0.01, 4096).unwrap();
        assert!(result.crosses_nominal_threshold);
        assert!(!result.prospective_contract_verified);
        assert!(!result.rejects_baseline);
        let tiny = compare(model.path(), baseline.path(), 20, f64::from_bits(1), 4096).unwrap();
        assert!(tiny.threshold.is_finite());
    }

    #[test]
    fn refuses_reordered_malformed_and_misidentified_scores() {
        let baseline = log(&[score(2, 11, 0.0), score(3, 12, 0.0)]);
        let reversed_observations = log(&[score(2, 12, 0.0), score(3, 11, 0.0)]);
        let reversed_sequences = log(&[score(3, 11, 0.0), score(2, 12, 0.0)]);
        let mut tampered = score(2, 11, 0.0);
        tampered["observation_sha256"] = json!("0".repeat(64));
        let wrong_hash = log(&[tampered, score(3, 12, 0.0)]);
        let mut kind_mismatch = score(2, 11, 0.0);
        kind_mismatch["observation_kind"] = json!("public_arrival");
        let wrong_kind = log(&[kind_mismatch, score(3, 12, 0.0)]);
        let mut malformed = log(&[score(2, 11, 0.0), score(3, 12, 0.0)]);
        writeln!(malformed, "{{").unwrap();
        let mut edited_batch = batch(&[score(2, 11, 0.0), score(3, 12, 0.0)]);
        edited_batch["records"][0]["log_likelihood"] = json!(8.0);
        let forged_batch = log(&[edited_batch]);
        for model in [
            reversed_observations,
            reversed_sequences,
            wrong_hash,
            wrong_kind,
            malformed,
            forged_batch,
        ] {
            assert!(compare(model.path(), baseline.path(), 20, 0.01, 4096).is_err());
        }
    }
}
