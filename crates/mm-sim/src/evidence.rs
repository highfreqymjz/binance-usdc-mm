//! Evidence recording for offline validation (chapter 14 §9).
//!
//! Manifests, hashes and reproducible commands; no real account data.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Immutable record of one validation run for the evidence ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub run_id: String,
    pub scenario_id: String,
    pub code_sha256: String,
    pub config_sha256: String,
    pub seed: u64,
    pub mean_net_increment: f64,
    pub worst_path_loss: f64,
    pub path_count: usize,
    pub oracle_agreements: usize,
    pub oracle_disagreements: usize,
    pub economic_effective: bool,
    pub timestamp_ns: u64,
}

/// Evidence manifest: pointers to fixtures, hashes and commands for replay.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvidenceManifest {
    pub records: Vec<EvidenceRecord>,
    pub fixtures: BTreeMap<String, String>, // name -> sha256
    pub commands: Vec<String>,
}

impl EvidenceManifest {
    pub fn add(&mut self, record: EvidenceRecord) {
        self.records.push(record);
    }

    pub fn fixture_hash(&self, name: &str) -> Option<&str> {
        self.fixtures.get(name).map(|s| s.as_str())
    }
}

/// Compute sha256 hex of a byte slice (offline evidence identity).
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
