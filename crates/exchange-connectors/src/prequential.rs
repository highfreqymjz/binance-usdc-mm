//! Out-of-time prequential comparison of two installed joint models on the
//! SAME real observations (#96 statistical qualification).
//!
//! The only scores used are the `prediction_scored` records the installed
//! kernel itself added to the canonical filter (`mm_core::learning`): each is
//! the log predictive density of an actual observation given only the past,
//! so their sum is a prequential log score. Two lineages (the release and a
//! baseline, the latter refiltered over the same evidence with
//! `Engine::replace_model_refiltered`) are joined on the observation identity.
//!
//! Test (anytime-valid, no boundedness assumed): under the null that the
//! baseline is the true law of the observations, the likelihood ratio
//! Π q_model / q_baseline over the held-out observations is a nonnegative
//! martingale with mean one, so by Ville's inequality
//!   P(sup_n Σ_{i≤n} (ℓ_model − ℓ_baseline) >= ln(1/α)) <= α.
//! `rejects_baseline` is that event. It rejects the baseline in favour of the
//! model; it does not prove the model true, qualify actions it never scored,
//! or bound future losses. Observation sets that differ are refused.
use crate::Result;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::Path;

#[derive(Debug, Clone)]
struct Scored {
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
    /// Largest running sum over the held-out sequence (the Ville statistic).
    pub holdout_running_maximum: f64,
    pub rejects_baseline: bool,
    pub by_kind: BTreeMap<String, KindSummary>,
    pub caveats: Vec<String>,
}

fn find_scored(value: &Value) -> Option<&Value> {
    if value.get("kind").and_then(Value::as_str) == Some("prediction_scored") {
        return Some(value);
    }
    value.as_object()?.values().find_map(find_scored)
}

fn read(path: &Path, maximum_bytes: u64) -> Result<BTreeMap<String, Scored>> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > maximum_bytes {
        return Err(format!("{} exceeds the byte bound", path.display()));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = BTreeMap::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(record) = find_scored(&value) else {
            continue;
        };
        let identity = record["observation_sha256"]
            .as_str()
            .ok_or("scored record without observation identity")?
            .to_owned();
        let log_likelihood = record["log_likelihood"]
            .as_f64()
            .ok_or("scored record without log likelihood")?;
        if !log_likelihood.is_finite() {
            return Err("nonfinite prequential log likelihood".into());
        }
        let scored = Scored {
            clock_ns: record["clock_ns"]
                .as_u64()
                .ok_or("scored record without clock")?,
            kind: record["observation_kind"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned(),
            log_likelihood,
        };
        if out.insert(identity, scored).is_some() {
            return Err("one observation scored twice in a lineage".into());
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
    if model.len() != baseline.len() || model.keys().any(|k| !baseline.contains_key(k)) {
        return Err(
            "the lineages scored different observation sets; a prequential comparison needs the same real observations".into(),
        );
    }
    let mut rows: Vec<(&Scored, &Scored)> = model.iter().map(|(k, m)| (m, &baseline[k])).collect();
    rows.sort_by_key(|(m, _)| m.clock_ns);
    let mut training = 0u64;
    let mut holdout = 0u64;
    let mut sum = 0.0f64;
    let mut running_maximum = f64::NEG_INFINITY;
    let mut by_kind: BTreeMap<String, KindSummary> = BTreeMap::new();
    for (m, b) in rows {
        if m.clock_ns != b.clock_ns || m.kind != b.kind {
            return Err("joined observation differs in time or kind between lineages".into());
        }
        if m.clock_ns < split_ns {
            training += 1;
            continue;
        }
        let difference = m.log_likelihood - b.log_likelihood;
        holdout += 1;
        sum += difference;
        running_maximum = running_maximum.max(sum);
        let entry = by_kind.entry(m.kind.clone()).or_insert(KindSummary {
            observations: 0,
            log_likelihood_ratio: 0.0,
        });
        entry.observations += 1;
        entry.log_likelihood_ratio += difference;
    }
    if !sum.is_finite() {
        return Err("prequential log likelihood ratio overflow".into());
    }
    let threshold = (1.0 / alpha).ln();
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
        rejects_baseline: holdout > 0 && running_maximum >= threshold,
        by_kind,
        caveats: vec![
            "Ville test of the baseline as the true observation law; it never proves the model true".into(),
            "covers only observations both lineages scored; unscored, gap or duplicate observations are outside it".into(),
            "public-market scores qualify no own-order component; own-order components need real own orders".into(),
            "no future loss bound or economic permission follows".into(),
        ],
    })
}
