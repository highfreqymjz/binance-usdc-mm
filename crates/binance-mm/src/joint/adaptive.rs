//! Common-horizon MPC refinement. Stability is empirical under shared paths;
//! numerical convergence is never presented as a model-bias certificate.
use super::{
    Budget,
    compute::{self, Work},
    control::Simulation,
    inference::{Belief, HiddenModel},
    mpc::{self, Proposal, Request},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub maximum_horizon: f64,
    pub growth_factor: f64,
    pub absolute_value_tolerance: f64,
    pub standard_error_multiple: f64,
    pub required_stable_extensions: usize,
    pub critical_times: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub horizon: f64,
    pub selected_point: Vec<i64>,
    pub value: f64,
    pub value_change: Option<f64>,
    pub sampling_error: Option<f64>,
    pub search_complete: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveProposal {
    pub proposal: Proposal,
    pub trace: Vec<Step>,
    pub empirically_stable: bool,
    pub stop_reason: String,
}
pub fn solve(
    model: &HiddenModel,
    belief: &Belief,
    request: &Request,
    settings: &Settings,
    budget: &Budget,
) -> Result<AdaptiveProposal> {
    let c = &request.simulation;
    if !settings.maximum_horizon.is_finite()
        || settings.maximum_horizon < c.horizon
        || settings.maximum_horizon > c.continuation_end
        || !settings.growth_factor.is_finite()
        || settings.growth_factor <= 1.0
        || !settings.absolute_value_tolerance.is_finite()
        || settings.absolute_value_tolerance < 0.0
        || !settings.standard_error_multiple.is_finite()
        || settings.standard_error_multiple < 0.0
        || settings.required_stable_extensions == 0
        || settings
            .critical_times
            .iter()
            .any(|t| !t.is_finite() || *t <= belief.available_at)
    {
        return Err("invalid adaptive horizon contract".into());
    }
    let work = Work::new(
        Some(Duration::from_millis(request.deadline_millis)),
        u64::MAX,
    )?;
    let mut current = request.clone();
    let mut best = None;
    let mut trace = Vec::new();
    let mut stable = 0;
    work.run(|| {
        loop {
            let proposal = match mpc::solve(model, belief, &current, budget) {
                Ok(p) => p,
                Err(e) if compute::is_stop(&e) => {
                    let p = best.take().ok_or(e.clone())?;
                    return Ok(AdaptiveProposal {
                        proposal: p,
                        trace,
                        empirically_stable: false,
                        stop_reason: e,
                    });
                }
                Err(e) => return Err(e),
            };
            let mut change = None;
            let mut error = None;
            if let Some(previous) = &best {
                let previous: &Proposal = previous;
                let (delta, se) = mpc::paired_improvement(&proposal.holdout, &previous.holdout)?;
                change = Some(delta.abs());
                error = Some(se);
                if proposal.selected_point == previous.selected_point
                    && delta.abs()
                        <= settings.absolute_value_tolerance + settings.standard_error_multiple * se
                {
                    stable += 1;
                } else {
                    stable = 0;
                }
            }
            trace.push(Step {
                horizon: current.simulation.horizon,
                selected_point: proposal.selected_point.clone(),
                value: proposal.holdout.mean,
                value_change: change,
                sampling_error: error,
                search_complete: proposal.search.complete,
            });
            let stopped = proposal.stop_reason.clone();
            best = Some(proposal);
            if stable >= settings.required_stable_extensions {
                return Ok(AdaptiveProposal {
                    proposal: best.take().ok_or("missing horizon incumbent")?,
                    trace,
                    empirically_stable: true,
                    stop_reason: "value and action stable under common-path horizon extensions"
                        .into(),
                });
            }
            if let Some(reason) = stopped {
                return Ok(AdaptiveProposal {
                    proposal: best.take().ok_or("missing horizon incumbent")?,
                    trace,
                    empirically_stable: false,
                    stop_reason: reason,
                });
            }
            if current.simulation.horizon >= settings.maximum_horizon {
                return Ok(AdaptiveProposal {
                    proposal: best.take().ok_or("missing horizon incumbent")?,
                    trace,
                    empirically_stable: false,
                    stop_reason: "declared horizon support exhausted".into(),
                });
            }
            let elapsed = current.simulation.horizon - belief.available_at;
            let mut next = (belief.available_at + elapsed * settings.growth_factor)
                .min(settings.maximum_horizon);
            for t in settings
                .critical_times
                .iter()
                .chain(c.funding.iter().map(|f| &f.time))
            {
                if *t > current.simulation.horizon && *t < next {
                    next = *t;
                }
            }
            if next <= current.simulation.horizon {
                return Err("horizon extension lost floating-point resolution".into());
            }
            current.simulation.horizon = next;
            // The actual liquidation boundary and all scenario seeds stay fixed.
            // Reaching the numerical maximum is not a session stop instruction.
        }
    })
}

/// Minimum command/observation horizon from measured latency laws at a declared
/// quantile. The quantile is an error-budget input, not an economic order TTL.
pub fn latency_boundary(
    simulation: &Simulation,
    parameter: usize,
    start: f64,
    quantile: f64,
) -> Result<f64> {
    use super::latency::Clock;
    let model = simulation
        .latency
        .get(parameter)
        .ok_or("latency parameter outside support")?;
    let features = simulation
        .latency_features
        .get(parameter)
        .ok_or("latency features outside support")?;
    let mut duration = 0.0;
    for clock in [
        Clock::DurableIntent,
        Clock::SocketQueue,
        Clock::SendEffective,
        Clock::MarketPublic,
        Clock::MatchPrivate,
    ] {
        compute::checkpoint()?;
        duration += model.get(clock)?.quantile(0.0, quantile, features)?;
    }
    let boundary = start + duration;
    if !boundary.is_finite() {
        return Err("latency horizon overflow".into());
    }
    Ok(boundary)
}
