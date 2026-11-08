//! Versioned, replayable offline jobs. No account credentials or network sends.
use super::{
    Budget,
    artifact::Artifact,
    control::{self, Plan, Simulation},
    hawkes::Parameters,
    inference::{Belief, HiddenModel, Observation},
    market::Market,
    mpc::{self, Continuation, Request},
    numeric::{FitOptions, Random},
    training::{self, EventWindow},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Job {
    Core(Box<super::core::Cycle>),
    FinitePomdp {
        kernel: super::pomdp::Kernel,
        prior: Vec<f64>,
        steps: usize,
        tail_alpha: f64,
        remaining_tail_budget: f64,
        budget: Budget,
    },
    FitExact {
        initial: Parameters,
        windows: Vec<EventWindow>,
        ridge: f64,
        options: FitOptions,
        budget: Budget,
    },
    FitAggregated {
        model: HiddenModel,
        belief: Belief,
        observations: Vec<Observation>,
        paths: usize,
        seed: u64,
        options: FitOptions,
        budget: Budget,
    },
    Infer {
        model: HiddenModel,
        initial: Market,
        observations: Vec<Observation>,
        paths: usize,
        seed: u64,
        budget: Budget,
    },
    Evaluate {
        model: HiddenModel,
        belief: Belief,
        plan: Plan,
        simulation: Box<Simulation>,
        continuation: Continuation,
        seeds: Vec<u64>,
        budget: Budget,
    },
    Solve {
        model: HiddenModel,
        belief: Belief,
        request: Box<Request>,
        budget: Budget,
    },
    VerifyArtifact {
        artifact: Box<Artifact>,
    },
}
impl Job {
    pub fn run(self) -> Result<serde_json::Value> {
        let json = |x| Ok(x);
        match self {
            Self::Core(cycle) => serde_json::to_value(cycle.run()?).map_err(|e| e.to_string()),
            Self::FinitePomdp {
                kernel,
                prior,
                steps,
                tail_alpha,
                remaining_tail_budget,
                budget,
            } => serde_json::to_value(super::pomdp::solve(
                &kernel,
                &prior,
                steps,
                tail_alpha,
                remaining_tail_budget,
                &budget,
            )?)
            .map_err(|e| e.to_string()),
            Self::FitExact {
                initial,
                windows,
                ridge,
                options,
                budget,
            } => {
                let (parameters, fit) =
                    training::fit_exact(&initial, &windows, ridge, &options, &budget)?;
                json(
                    serde_json::json!({"parameters":parameters,"fit":fit,"semantics":"exact latent events or augmented paths; not public aggTrade event counts"}),
                )
            }
            Self::FitAggregated {
                model,
                belief,
                observations,
                paths,
                seed,
                options,
                budget,
            } => serde_json::to_value(training::fit_aggregated(
                &model,
                &belief,
                &observations,
                paths,
                seed,
                &options,
                &budget,
            )?)
            .map_err(|e| e.to_string()),
            Self::Infer {
                model,
                initial,
                observations,
                paths,
                seed,
                budget,
            } => {
                let mut belief = Belief::new(&model, initial, &budget)?;
                let mut rng = Random::new(seed);
                let mut diagnostics = Vec::new();
                for o in observations {
                    diagnostics.push(belief.update(&model, &o, paths, &mut rng, &budget)?);
                }
                json(serde_json::json!({"belief":belief,"diagnostics":diagnostics}))
            }
            Self::Evaluate {
                model,
                belief,
                plan,
                simulation,
                continuation,
                seeds,
                budget,
            } => serde_json::to_value(control::evaluate(
                &model,
                &belief,
                &plan,
                &simulation,
                &seeds,
                || continuation.policy(),
                &budget,
            )?)
            .map_err(|e| e.to_string()),
            Self::Solve {
                model,
                belief,
                request,
                budget,
            } => serde_json::to_value(mpc::solve(&model, &belief, &request, &budget)?)
                .map_err(|e| e.to_string()),
            Self::VerifyArtifact { artifact } => {
                artifact.verify()?;
                json(
                    serde_json::json!({"verified":true,"version":artifact.version,"hash":artifact.content_sha256,"provenance":artifact.evidence.provenance}),
                )
            }
        }
    }
}
