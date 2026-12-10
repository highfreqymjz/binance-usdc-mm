//! One-time import of compatible learning evidence from a previous
//! instance (final closeout §8).
//!
//! A new instance starts a new ledger, and its own learning checkpoint
//! names that ledger only. The evidence its predecessor learned is offered
//! once, on the new ledger's first formation, through `learning_import`:
//! the predecessor's configuration and its learning checkpoint. Nothing is
//! imported unless every condition below holds for the block concerned, and
//! nothing is imported twice:
//!
//! * the checkpoint is the predecessor's: its binding is the identity the
//!   predecessor's configuration computes, and that identity is not this
//!   instance's (its own checkpoint is continued, never imported);
//! * the instrument is the same (`contract.identity`): evidence about
//!   another instrument is about other events;
//! * blocks are judged one by one, by what their numbers mean:
//!   - public-law blocks (the market statistics, the disposal depth, the
//!     touch depth, the funding calibration, the public Hawkes law, the
//!     Official-Mark law, the public service layer) need the same public
//!     learning policy (its identity under this instance's binding, which
//!     fixes the model clock origin and every bound the laws were formed
//!     under);
//!   - execution blocks (own-order execution, operating windows, inventory
//!     exits, the report clock, the zero-time observation) also need the
//!     same lifecycle policy and the same execution protocol
//!     (`execution` configuration);
//!   - authorization-bound blocks (the operating constraints, the terminal
//!     disposal observation of the predecessor's window, the last refusal)
//!     and the stream admission gate are never imported: they are derived
//!     from, or name, the predecessor's authorization and streams;
//! * a block that names a record of the predecessor's ledger (a nonzero
//!   sequence, sequence list or chain hash anywhere inside) cannot continue
//!   in another ledger, where those positions mean other records; it is
//!   dropped and learned again from this ledger;
//! * the model version: a block that does not decode as this build's type
//!   (another schema) is dropped and learned again;
//! * time: the predecessor's last receipt must precede this ledger's first
//!   record (`host`), so no observation is in both;
//! * the import happens only when this ledger's whole history from its
//!   first record is observed after it and no own checkpoint ever existed;
//!   the record of what was imported is saved with the statistics, and a
//!   later own checkpoint is what continues them.
//!
//! Everything still open in an imported block is closed as a restart closes
//! it (immature labels interrupted, exposures censored), never counted as a
//! zero.

use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;

/// The predecessor whose evidence is offered (`ConfigFile::learning_import`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LearningImport {
    /// The predecessor's configuration file.
    pub source_config: PathBuf,
    /// The predecessor's learning checkpoint (`trader-learning-v*.json.gz`).
    pub source_checkpoint: PathBuf,
}

/// What was imported and what was not, saved with the statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRecord {
    pub source_identity: String,
    pub source_sequence: u64,
    pub source_chain_hash: String,
    pub source_checkpoint_sha256: String,
    pub source_schema: u32,
    pub source_last_receive_ns: u64,
    pub imported: Vec<String>,
    pub dropped: Vec<(String, String)>,
}

/// The compatibility facts, computed by `host` from both configurations.
pub(super) struct Compatibility {
    pub same_instrument: bool,
    pub same_public_policy: bool,
    pub same_lifecycle_policy: bool,
    pub same_execution_protocol: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    PublicLaw,
    Execution,
    Never(&'static str),
    /// Carried as is: the provenance of the evidence itself.
    Provenance,
}

/// The control statistics' blocks (`LearnerState` fields).
const CONTROL_BLOCKS: &[(&str, Class)] = &[
    ("statistics", Class::PublicLaw),
    ("exit_depth", Class::PublicLaw),
    ("touch_depth", Class::PublicLaw),
    ("funding_forecast_calibration", Class::PublicLaw),
    ("execution", Class::Execution),
    ("windows", Class::Execution),
    ("inventory_exits", Class::Execution),
    ("report_delay", Class::Execution),
    ("latest_zero_time_observation", Class::Execution),
    ("terminal_disposal", Class::Never("the terminal disposal observation of the predecessor's authorization window")),
    ("constraints", Class::Never("derived from the predecessor's authorization")),
    ("last_refusal", Class::Never("the predecessor's own refusal")),
    ("began_without_history", Class::Provenance),
    ("imported", Class::Provenance),
];

/// The public statistics' coupled groups (`PublicState` fields): a group
/// is imported whole or not at all.
const PUBLIC_GROUPS: &[(&str, &[&str], Class)] = &[
    ("public.official_mark", &["official_mark"], Class::PublicLaw),
    ("public.public_service", &["public_service"], Class::PublicLaw),
    ("public.hawkes", &[
        "runs", "window_evicted", "run_serial", "collected", "last_receive_ns", "fitted_at", "incumbent",
        "trainer", "qualified", "fits_started", "fits_refused", "parameter_publications", "last_refusal",
        "last_decision", "mark_bins", "depth_levels",
    ], Class::PublicLaw),
    ("public.gate", &["gate"], Class::Never("the predecessor's stream admission state")),
];

/// Whether `value` names a record of a ledger: a nonzero sequence, a
/// sequence list or a chain hash anywhere inside.
fn names_ledger_records(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, inner)| {
            let positional = key == "sequence" || key == "sequences" || key.ends_with("_sequence")
                || key.ends_with("_sequences") || key == "chain_hash" || key == "chain_sha256";
            (positional && !matches!(inner, Value::Null) && inner != &Value::from(0u64)
                && inner.as_array().is_none_or(|items| !items.is_empty()))
                || names_ledger_records(inner)
        }),
        Value::Array(items) => items.iter().any(names_ledger_records),
        _ => false,
    }
}

fn admitted(class: Class, facts: &Compatibility) -> std::result::Result<(), String> {
    match class {
        Class::Never(reason) => Err(reason.into()),
        Class::Provenance => Ok(()),
        Class::PublicLaw if !facts.same_public_policy => Err("another public learning policy".into()),
        Class::Execution if !facts.same_public_policy => Err("another public learning policy".into()),
        Class::Execution if !facts.same_lifecycle_policy => Err("another lifecycle policy".into()),
        Class::Execution if !facts.same_execution_protocol => Err("another execution protocol".into()),
        _ => Ok(()),
    }
}

/// The selected statistics: `control_default`/`public_default` are this
/// build's empty statistics encoded; each admitted block replaces its
/// default when it decodes as this build's type.
pub(super) struct Selected<C, P> {
    pub control: C,
    pub public: P,
    pub record: ImportRecord,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn select<C: serde::de::DeserializeOwned + Serialize + Default, P: serde::de::DeserializeOwned + Serialize + Default>(
    facts: &Compatibility,
    source_identity: String,
    source_schema: u32,
    source_checkpoint_sha256: String,
    progress: Value,
) -> Result<Selected<C, P>> {
    if !facts.same_instrument {
        return Err("the predecessor learned another instrument: nothing is imported".into());
    }
    let mut progress = match progress {
        Value::Object(map) => map,
        _ => return Err("the predecessor's checkpoint is not an object".into()),
    };
    let source_sequence = progress.get("sequence").and_then(Value::as_u64)
        .ok_or("the predecessor's checkpoint has no cut")?;
    let source_chain_hash = progress.get("chain_hash").and_then(Value::as_str)
        .ok_or("the predecessor's checkpoint has no chain hash")?.to_owned();
    let mut source_control = match progress.remove("control") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let mut source_public = match progress.remove("public") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let source_last_receive_ns = source_public.get("last_receive_ns").and_then(Value::as_u64).unwrap_or(0);
    let mut imported = Vec::new();
    let mut dropped = Vec::new();

    // Control blocks, each alone against this build's empty statistics.
    let Value::Object(mut control) = serde_json::to_value(C::default()).map_err(|e| e.to_string())? else {
        return Err("empty control statistics do not encode as an object".into());
    };
    for &(name, class) in CONTROL_BLOCKS {
        let Some(block) = source_control.remove(name) else { continue };
        if let Err(reason) = admitted(class, facts) {
            dropped.push((name.to_owned(), reason));
            continue;
        }
        if class != Class::Provenance && names_ledger_records(&block) {
            dropped.push((name.to_owned(), "names records of the predecessor's ledger".into()));
            continue;
        }
        let mut trial = control.clone();
        trial.insert(name.to_owned(), block);
        if serde_json::from_value::<C>(Value::Object(trial.clone())).is_ok() {
            control = trial;
            imported.push(name.to_owned());
        } else {
            dropped.push((name.to_owned(), "does not decode as this build's statistics".into()));
        }
    }
    for (name, _) in source_control {
        dropped.push((name, "no block of this build".into()));
    }

    // Public groups, each whole.
    let Value::Object(mut public) = serde_json::to_value(P::default()).map_err(|e| e.to_string())? else {
        return Err("empty public statistics do not encode as an object".into());
    };
    for &(name, fields, class) in PUBLIC_GROUPS {
        let blocks: Vec<(String, Value)> = fields.iter()
            .filter_map(|field| source_public.remove(*field).map(|value| ((*field).to_owned(), value)))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        if let Err(reason) = admitted(class, facts) {
            dropped.push((name.to_owned(), reason));
            continue;
        }
        if blocks.iter().any(|(_, value)| names_ledger_records(value)) {
            dropped.push((name.to_owned(), "names records of the predecessor's ledger".into()));
            continue;
        }
        let mut trial = public.clone();
        for (field, value) in blocks {
            trial.insert(field, value);
        }
        if serde_json::from_value::<P>(Value::Object(trial.clone())).is_ok() {
            public = trial;
            imported.push(name.to_owned());
        } else {
            dropped.push((name.to_owned(), "does not decode as this build's statistics".into()));
        }
    }
    for (name, _) in source_public {
        dropped.push((format!("public.{name}"), "no block of this build".into()));
    }

    let control = serde_json::from_value::<C>(Value::Object(control)).map_err(|e| e.to_string())?;
    let public = serde_json::from_value::<P>(Value::Object(public)).map_err(|e| e.to_string())?;
    Ok(Selected {
        control,
        public,
        record: ImportRecord {
            source_identity,
            source_sequence,
            source_chain_hash,
            source_checkpoint_sha256,
            source_schema,
            source_last_receive_ns,
            imported,
            dropped,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Control {
        statistics: Option<Value>,
        execution: Option<Value>,
        constraints: Option<Value>,
    }

    #[derive(Default, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Public {
        official_mark: Option<Value>,
        gate: Option<Value>,
        last_receive_ns: u64,
    }

    fn facts(protocol: bool) -> Compatibility {
        Compatibility { same_instrument: true, same_public_policy: true, same_lifecycle_policy: true, same_execution_protocol: protocol }
    }

    #[test]
    fn blocks_are_judged_by_meaning_position_and_decoding() {
        let progress = serde_json::json!({
            "sequence": 900, "chain_hash": "ab",
            "control": {
                "statistics": {"touch_shifts": [3, 4]},
                "execution": {"labels": {"count": 2}},
                "constraints": {"gamma": 1},
                "retired_block": {}
            },
            "public": {
                "official_mark": {"through": {"sequence": 880, "chain_hash": "cd"}},
                "gate": {"open": true},
                "last_receive_ns": 5
            }
        });
        let selected = select::<Control, Public>(&facts(false), "old".into(), 7, "sha".into(), progress).unwrap();
        assert_eq!(selected.control.statistics, Some(serde_json::json!({"touch_shifts": [3, 4]})));
        assert!(selected.control.execution.is_none());
        assert!(selected.control.constraints.is_none());
        assert!(selected.public.official_mark.is_none());
        assert!(selected.public.gate.is_none());
        let reasons: std::collections::BTreeMap<_, _> = selected.record.dropped.iter().cloned().collect();
        assert_eq!(reasons["execution"], "another execution protocol");
        assert_eq!(reasons["public.official_mark"], "names records of the predecessor's ledger");
        assert_eq!(reasons["retired_block"], "no block of this build");
        assert_eq!(selected.record.source_last_receive_ns, 5);
        assert_eq!(selected.record.imported, vec!["statistics".to_owned()]);
    }

    #[test]
    fn another_instrument_imports_nothing() {
        let mut other = facts(true);
        other.same_instrument = false;
        assert!(select::<Control, Public>(&other, "old".into(), 7, "sha".into(), serde_json::json!({})).is_err());
    }

    #[test]
    fn zero_and_empty_positions_name_no_record() {
        assert!(!names_ledger_records(&serde_json::json!({"last_sequence": null, "sequences": [], "through_sequence": 0})));
        assert!(names_ledger_records(&serde_json::json!({"deep": [{"trained_through_sequence": 4}]})));
    }
}
