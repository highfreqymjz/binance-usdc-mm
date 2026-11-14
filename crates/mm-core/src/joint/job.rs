//! Versioned scoring, verification, economic-diagnostic, and reference jobs.
//! Fitting and release construction are owned by the connector-side
//! `calibrate-release` / `build-release` pipeline. Jobs never authenticate,
//! choose a production action, or send orders.
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Job {
    ScoreObserved {
        model: Box<super::belief_qvi::Model>,
        data: Vec<crate::joint::observed_training::Sequence>,
        propagation: super::belief_qvi::Propagation,
        maximum_intervals: usize,
    },
    VerifyObservedArtifact {
        artifact: Box<super::qvi_runtime::Artifact>,
    },
    SolveFiniteBelief {
        model: super::observable::FiniteModel,
        risk_limit: f64,
        maximum_policies: usize,
    },
    SolveObservableSmdp {
        problem: super::smdp::Problem,
    },
    MarginalLots {
        scenarios: Vec<super::evidence::LotScenario>,
        maximum_lots: usize,
    },
    EconomicReport {
        windows: Vec<super::evidence::Window>,
    },
    CalibrateOutcomes {
        rows: Vec<super::evidence::FillCalibrationRow>,
        seed: u64,
    },
}
impl Job {
    pub fn run(self) -> Result<serde_json::Value> {
        match self {
            Self::ScoreObserved { model, data, propagation, maximum_intervals } => serde_json::to_value(crate::joint::observed_training::score(&model, &data, &propagation, maximum_intervals)?),
            Self::VerifyObservedArtifact { artifact } => {
                artifact.validate()?;
                Ok(serde_json::json!({"validated":true,"model_hash":super::controller::fingerprint(&artifact.model)?}))
            },
            Self::SolveFiniteBelief { model, risk_limit, maximum_policies } => {
                let problem = model.compile()?;
                Ok(serde_json::json!({"solution":problem.solve_constrained(0,risk_limit,maximum_policies)?,"nodes":problem.nodes.len(),"purpose":"reference_only","semantics":"finite mathematical oracle; supplied dynamics require validation; never a production policy or release artifact"}))
            },
            Self::SolveObservableSmdp { problem } => Ok(serde_json::json!({"solution":problem.solve()?,"purpose":"reference_only","semantics":"finite mathematical oracle; path risk diagnostic only; never a production policy or release artifact"})),
            Self::MarginalLots { scenarios, maximum_lots } => serde_json::to_value(super::evidence::marginal_lots(&scenarios, maximum_lots)?),
            Self::EconomicReport { windows } => serde_json::to_value(super::evidence::report(&windows)?),
            Self::CalibrateOutcomes { rows, seed } => serde_json::to_value(super::evidence::calibrate(&rows, seed)?),
        }.map_err(|e| e.to_string())
    }
}
