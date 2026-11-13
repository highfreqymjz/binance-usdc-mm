//! Versioned jobs for the single observed joint model and economic diagnostics.
//! The legacy latent-history, direct-policy and independent MPC dispatches have
//! been removed. Jobs never authenticate or send orders.
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Job {
    FitObserved {
        request: Box<crate::joint::observed_training::Request>,
    },
    ScoreObserved {
        model: Box<super::belief_qvi::Model>,
        data: Vec<crate::joint::observed_training::Sequence>,
        propagation: super::belief_qvi::Propagation,
        maximum_intervals: usize,
    },
    CompileObservedCore {
        program: Box<super::compile::Program>,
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
    /// Drift/variance of one feature (audit A3).
    FitDiffusion {
        request: super::fitting::DiffusionRequest,
    },
    /// Exponential Hawkes parameters of marked channels (audit A3).
    FitHawkes {
        request: Box<super::fitting::HawkesRequest>,
    },
    /// Delay hazard; without samples the prior is returned as `no_data`.
    FitLatency {
        request: Box<super::fitting::LatencyRequest>,
    },
    /// Observed rate fields fitted through the compiler program.
    FitProgram {
        request: Box<super::fitting::ProgramFitRequest>,
    },
}
impl Job {
    pub fn run(self) -> Result<serde_json::Value> {
        match self {
            Self::FitObserved { request } => serde_json::to_value(crate::joint::observed_training::fit(&request)?),
            Self::ScoreObserved { model, data, propagation, maximum_intervals } => serde_json::to_value(crate::joint::observed_training::score(&model, &data, &propagation, maximum_intervals)?),
            Self::CompileObservedCore { program } => serde_json::to_value(program.compile()?),
            Self::VerifyObservedArtifact { artifact } => {
                artifact.validate()?;
                Ok(serde_json::json!({"validated":true,"model_hash":super::controller::fingerprint(&artifact.model)?}))
            },
            Self::SolveFiniteBelief { model, risk_limit, maximum_policies } => {
                let problem = model.compile()?;
                Ok(serde_json::json!({"solution":problem.solve_constrained(0,risk_limit,maximum_policies)?,"nodes":problem.nodes.len(),"semantics":"finite mathematical oracle; supplied dynamics require validation"}))
            },
            Self::SolveObservableSmdp { problem } => Ok(serde_json::json!({"solution":problem.solve()?,"semantics":"finite mathematical oracle; path risk diagnostic only"})),
            Self::MarginalLots { scenarios, maximum_lots } => serde_json::to_value(super::evidence::marginal_lots(&scenarios, maximum_lots)?),
            Self::EconomicReport { windows } => serde_json::to_value(super::evidence::report(&windows)?),
            Self::CalibrateOutcomes { rows, seed } => serde_json::to_value(super::evidence::calibrate(&rows, seed)?),
            Self::FitDiffusion { request } => serde_json::to_value(super::fitting::fit_diffusion(&request)?),
            Self::FitHawkes { request } => serde_json::to_value(super::fitting::fit_hawkes(&request)?),
            Self::FitLatency { request } => serde_json::to_value(super::fitting::fit_latency(&request)?),
            Self::FitProgram { request } => serde_json::to_value(super::fitting::fit_program(&request)?),
        }.map_err(|e| e.to_string())
    }
}
