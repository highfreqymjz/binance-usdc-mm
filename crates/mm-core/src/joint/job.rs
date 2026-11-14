//! Versioned jobs for the single observed joint model.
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
                Ok(serde_json::json!({"validated":true,"model_hash":super::identity::fingerprint(&artifact.model)?}))
            },
            Self::FitDiffusion { request } => serde_json::to_value(super::fitting::fit_diffusion(&request)?),
            Self::FitHawkes { request } => serde_json::to_value(super::fitting::fit_hawkes(&request)?),
            Self::FitLatency { request } => serde_json::to_value(super::fitting::fit_latency(&request)?),
            Self::FitProgram { request } => serde_json::to_value(super::fitting::fit_program(&request)?),
        }.map_err(|e| e.to_string())
    }
}
