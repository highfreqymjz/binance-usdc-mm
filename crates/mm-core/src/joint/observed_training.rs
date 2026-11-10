//! Observed-event likelihood and fitting on a finite LOCAL execution model.
//! No latent whole-market event paths, smoothing labels, or trade actions are
//! reconstructed. Fixed delivery batches require their own observation law;
//! this API accepts event-driven observations and right-censored intervals.
use super::{
    belief_qvi::{Affine, Model, Propagation},
    numeric::{Fit, FitOptions, minimize},
    qvi::State,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Received {
    pub end: f64,
    /// Action actually in effect on the preceding interval, not a fitted label.
    pub flow: String,
    /// None is an observed timer/censoring boundary with no received event.
    pub label: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    pub initial: State,
    pub start: f64,
    pub received: Vec<Received>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Score {
    pub log_likelihood: f64,
    pub events: usize,
    pub intervals: usize,
    pub final_states: Vec<State>,
}
pub fn score(
    model: &Model,
    data: &[Sequence],
    options: &Propagation,
    maximum_intervals: usize,
) -> Result<Score> {
    model.validate()?;
    if data.is_empty() || maximum_intervals == 0 {
        return Err("empty observed data or interval budget".into());
    }
    let mut report = Score {
        log_likelihood: 0.,
        events: 0,
        intervals: 0,
        final_states: vec![],
    };
    for sequence in data {
        model.probabilities(&sequence.initial)?;
        if !sequence.start.is_finite() || sequence.received.is_empty() {
            return Err("invalid observed sequence".into());
        }
        let mut state = sequence.initial.clone();
        let mut time = sequence.start;
        for received in &sequence.received {
            if !received.end.is_finite()
                || received.end <= time
                || report.intervals == maximum_intervals
            {
                return Err("nonadvancing observation clock or interval capacity exceeded".into());
            }
            let (next, likelihood) = model.receive(
                &state,
                &received.flow,
                time,
                received.end,
                received.label.as_deref(),
                options,
            )?;
            state = next;
            report.log_likelihood += likelihood;
            if received.label.is_some() {
                report.events += 1;
            }
            if !report.log_likelihood.is_finite() {
                return Err("observed likelihood overflow".into());
            }
            report.intervals += 1;
            time = received.end;
        }
        report.final_states.push(state);
    }
    Ok(report)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Transition {
    Scheduled {
        label: String,
        source: usize,
        destination: usize,
    },
    Hidden {
        source: usize,
        destination: usize,
    },
    Received {
        label: String,
        source: usize,
        destination: usize,
    },
}
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Constraint {
    #[default]
    Nonnegative,
    Signed,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RateField {
    #[serde(default)]
    pub constraint: Constraint,
    pub mode: usize,
    pub flow: String,
    pub transition: Transition,
    /// None selects the intercept; Some selects a nonnegative feature weight.
    pub coefficient: Option<usize>,
}
impl RateField {
    fn field<'a>(&self, model: &'a mut Model) -> Result<&'a mut f64> {
        let flow = model
            .modes
            .get_mut(self.mode)
            .and_then(|m| m.flows.iter_mut().find(|f| f.id == self.flow))
            .ok_or("unknown fitted local flow")?;
        let (matrix, source, destination) = match &self.transition {
            Transition::Scheduled {
                label,
                source,
                destination,
            } => {
                let law = flow
                    .scheduled
                    .as_mut()
                    .ok_or("fitted flow has no scheduled law")?;
                let mark = law
                    .observations
                    .iter_mut()
                    .find(|m| &m.label == label)
                    .ok_or("unknown fitted scheduled mark")?;
                (&mut mark.kernel, *source, *destination)
            }
            Transition::Hidden {
                source,
                destination,
            } => {
                if source == destination {
                    return Err("hidden generator diagonal is not a free parameter".into());
                }
                (&mut flow.hidden_rates, *source, *destination)
            }
            Transition::Received {
                label,
                source,
                destination,
            } => {
                let mark = flow
                    .observations
                    .iter_mut()
                    .find(|m| &m.label == label)
                    .ok_or("unknown fitted observation mark")?;
                (&mut mark.kernel, *source, *destination)
            }
        };
        let field: &mut Affine = matrix
            .get_mut(source)
            .and_then(|r| r.get_mut(destination))
            .ok_or("unknown fitted local transition")?;
        match self.coefficient {
            None => Ok(&mut field.intercept),
            Some(axis) => field
                .coefficients
                .get_mut(axis)
                .ok_or_else(|| "unknown fitted feature axis".into()),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub initial: Model,
    pub data: Vec<Sequence>,
    pub parameters: Vec<RateField>,
    pub propagation: Propagation,
    pub maximum_intervals: usize,
    pub options: FitOptions,
    pub ridge: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fitted {
    pub model: Model,
    pub fit: Fit,
    pub training_score: Score,
}
pub fn fit(request: &Request) -> Result<Fitted> {
    if request.parameters.is_empty()
        || request
            .parameters
            .iter()
            .map(|p| (p.mode, &p.flow, &p.transition, p.coefficient))
            .collect::<BTreeSet<_>>()
            .len()
            != request.parameters.len()
        || !request.ridge.is_finite()
        || request.ridge < 0.
    {
        return Err("invalid observed fitting parameters or regularizer".into());
    }
    score(
        &request.initial,
        &request.data,
        &request.propagation,
        request.maximum_intervals,
    )?;
    let mut template = request.initial.clone();
    let start = request
        .parameters
        .iter()
        .map(|p| {
            let value = *p.field(&mut template)?;
            if !value.is_finite() || (p.constraint == Constraint::Nonnegative && value < 0.0) {
                return Err("invalid initial local rate parameter".into());
            }
            Ok(if p.constraint == Constraint::Nonnegative {
                value.sqrt()
            } else {
                value
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decode = |values: &[f64]| -> Result<Model> {
        let mut model = request.initial.clone();
        for (p, v) in request.parameters.iter().zip(values) {
            let rate = if p.constraint == Constraint::Nonnegative {
                v * v
            } else {
                *v
            };
            if !rate.is_finite() {
                return Err("local rate overflow".into());
            }
            *p.field(&mut model)? = rate;
        }
        model.validate()?;
        Ok(model)
    };
    let fit = minimize(&start, &request.options, |values| {
        let model = decode(values)?;
        let likelihood = score(
            &model,
            &request.data,
            &request.propagation,
            request.maximum_intervals,
        )?
        .log_likelihood;
        Ok(-likelihood
            + request.ridge
                * request
                    .parameters
                    .iter()
                    .zip(values)
                    .map(|(p, v)| {
                        if p.constraint == Constraint::Nonnegative {
                            v.powi(4)
                        } else {
                            v.powi(2)
                        }
                    })
                    .sum::<f64>())
    })?;
    let model = decode(&fit.parameters)?;
    let training_score = score(
        &model,
        &request.data,
        &request.propagation,
        request.maximum_intervals,
    )?;
    Ok(Fitted {
        model,
        fit,
        training_score,
    })
}
