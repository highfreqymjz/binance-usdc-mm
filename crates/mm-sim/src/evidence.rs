//! Evidence records for offline runs: what was run (configuration hash and
//! seed) and what came out, so a run can be repeated and compared.

use crate::{
    economics::{DecomposedResult, PairedResult, StrategyResult, Verdict},
    reference::ReferenceReport,
    scenarios::{DriftCalibration, ExitDepthCalibration, LossLimitCalibration},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub scenario_id: String,
    pub config_sha256: String,
    pub seed: u64,
    pub paths: usize,
    pub results: Vec<StrategyResult>,
    pub paired: Vec<PairedResult>,
    /// The scenario's resolved path loss limit (None: not checked).
    pub loss_limit: Option<LossLimitCalibration>,
    /// The depth assumed beyond the window when bounding drawdowns.
    pub exit_depth: ExitDepthCalibration,
    /// The reference model, its regrets and model errors (None: not run).
    pub reference: Option<ReferenceReport>,
    /// The mid's drift on no-trade paths, one per experiment path.
    pub drift: DriftCalibration,
    /// The reference policy's P&L split, with the bounds on its net after
    /// the calibrated drift.
    pub reference_decomposition: DecomposedResult,
    pub verdict: Verdict,
}

/// SHA-256 hex of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
