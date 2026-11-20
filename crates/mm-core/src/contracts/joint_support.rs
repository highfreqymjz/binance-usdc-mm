//! Offline inspection of the active, compiled generator. Bounds on a field
//! inside the declared box are not bounds on paths leaving that box.
use super::{ModelRelease, SupportDomain};
use crate::Result;
use crate::joint::{
    belief_qvi::{
        Affine, HiddenHypothesis, JointLaw, JointMarkWealth, JointSourceAxes, RiskBudget,
        enclosure::FieldEnclosure,
    },
    controller::fingerprint,
    qvi::cell_enclosure::Interval,
    qvi_runtime::Binding,
};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct ReleasedJointSupport<'a> {
    #[serde(skip)]
    release: &'a ModelRelease,
    pub release_fingerprint: String,
    pub artifact_hash: &'a str,
    pub kernel_version: &'a str,
    pub prior_evidence_hash: &'a str,
    pub observable_support: &'a SupportDomain,
    pub binding: &'a Binding,
    pub hypotheses: &'a [HiddenHypothesis],
    pub memory_bindings: &'a [crate::joint::compile::MemoryAttachment],
    pub simplex_prefix: usize,
    field_box: Vec<Interval>,
    pub flows_by_mode: Vec<Vec<&'a str>>,
    pub truncated_axes: &'a [usize],
    pub physical_and_delivery_law: &'a JointLaw,
    pub mark_wealth: Option<&'a JointMarkWealth>,
    pub risk_budgets: &'a [RiskBudget],
    pub initial_risk_resources: &'a [f64],
    pub observation_schema: &'a crate::observation::Schema,
    pub batch_labels: &'a BTreeMap<String, Option<String>>,
    pub source_axes: &'a [JointSourceAxes],
}

#[derive(Debug, Serialize)]
pub enum FieldRange {
    ExactConstant(f64),
    Enclosed(Interval),
    Unknown(String),
}

#[derive(Debug, Serialize)]
pub enum FlowField<'a> {
    Drift {
        axis: usize,
    }, // axis units / s
    Variance {
        axis: usize,
    }, // axis units squared / s
    FactorVariance {
        factor: usize,
        loadings: &'a [f64],
    },
    RunningWealth {
        theta: usize,
    }, // settlement currency / s
    HiddenRate {
        from: usize,
        to: usize,
    }, // 1/s; diagonal is not an edge
    HiddenWealth {
        from: usize,
        to: usize,
    },
    MarkRate {
        label: &'a str,
        from: usize,
        to: usize,
    },
    BatchWeight {
        label: &'a str,
        from: usize,
        to: usize,
    }, // categorical, not 1/s
    MarkWealth {
        label: &'a str,
        scheduled: bool,
        from: usize,
        to: usize,
    },
}

impl ModelRelease {
    /// Inspect without conferring admission or assuming that the released
    /// grid is invariant. No placeholder axes, prices, or laws are added.
    pub fn joint_support(&self) -> Result<ReleasedJointSupport<'_>> {
        self.validate()?;
        let a = &self.artifact;
        let m = &a.model;
        let prefix = m
            .hidden_states
            .checked_sub(1)
            .ok_or("missing hidden states")?;
        if self.program.domain.axes.len() != m.dimension {
            return Err("joint support grid dimension differs from compiled model".into());
        }
        let mut field_box = Vec::with_capacity(m.dimension);
        for (i, axis) in self.program.domain.axes.iter().enumerate() {
            // The physical generator evaluates at each source theta, not at
            // a mesh posterior. All pure source prefixes must be included.
            let cell = if i < prefix {
                Interval {
                    lower: 0.0,
                    upper: 1.0,
                }
            } else {
                if axis.is_empty()
                    || axis.iter().any(|x| !x.is_finite())
                    || axis.windows(2).any(|w| w[0] >= w[1])
                {
                    return Err(format!("invalid released physical axis {i}"));
                }
                Interval {
                    lower: axis[0],
                    upper: axis[axis.len() - 1],
                }
            };
            field_box.push(cell);
        }
        Ok(ReleasedJointSupport {
            release: self,
            release_fingerprint: fingerprint(self)?,
            artifact_hash: &self.artifact_hash,
            kernel_version: &self.joint_kernel_version,
            prior_evidence_hash: &self.prior_evidence_hash,
            observable_support: &self.support,
            binding: &a.binding,
            hypotheses: &m.hypotheses,
            memory_bindings: &self.program.memory,
            simplex_prefix: prefix,
            field_box,
            truncated_axes: &m.truncated_axes,
            flows_by_mode: m
                .modes
                .iter()
                .map(|mode| mode.flows.iter().map(|f| f.id.as_str()).collect())
                .collect(),
            physical_and_delivery_law: &a.joint.law,
            mark_wealth: a.joint.mark_wealth.as_ref(),
            risk_budgets: &m.risk_budgets,
            initial_risk_resources: &self.risk_resources,
            observation_schema: &self.observation_schema,
            batch_labels: &self.batch_labels,
            source_axes: &a.joint.source_axes,
        })
    }
}

impl ReleasedJointSupport<'_> {
    pub fn field_box(&self) -> &[Interval] {
        &self.field_box
    }

    /// Stream the raw compiled fields for one identified row, before guards
    /// and mark normalization. No state enumeration or solve is performed.
    pub fn visit_flow_fields(
        &self,
        mode: usize,
        flow: &str,
        mut visit: impl FnMut(FlowField<'_>, &Affine, FieldRange) -> Result<()>,
    ) -> Result<()> {
        let f = self
            .release
            .artifact
            .model
            .modes
            .get(mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == flow))
            .ok_or("flow absent from release mode")?;
        let mut emit = |key, field: &Affine| {
            let range =
                if field.nonlinear.is_empty() && field.coefficients.iter().all(|&c| c == 0.0) {
                    FieldRange::ExactConstant(field.intercept)
                } else {
                    match field.enclose(&self.field_box) {
                        Ok(FieldEnclosure::Known(v)) => FieldRange::Enclosed(v),
                        Ok(FieldEnclosure::Unknown(reason)) => {
                            FieldRange::Unknown(format!("{reason:?}"))
                        }
                        Err(reason) => FieldRange::Unknown(reason),
                    }
                };
            visit(key, field, range)
        };
        for (axis, field) in f.drift.iter().enumerate() {
            emit(FlowField::Drift { axis }, field)?;
        }
        for (axis, field) in f.variance.iter().enumerate() {
            emit(FlowField::Variance { axis }, field)?;
        }
        for (factor, spec) in f.factors.iter().enumerate() {
            emit(
                FlowField::FactorVariance {
                    factor,
                    loadings: &spec.loadings,
                },
                &spec.variance,
            )?;
        }
        for (theta, field) in f.wealth_rate.iter().enumerate() {
            emit(FlowField::RunningWealth { theta }, field)?;
        }
        for (from, row) in f.hidden_rates.iter().enumerate() {
            for (to, rate) in row.iter().enumerate().filter(|(to, _)| *to != from) {
                emit(FlowField::HiddenRate { from, to }, rate)?;
                emit(
                    FlowField::HiddenWealth { from, to },
                    &f.hidden_wealth[from][to],
                )?;
            }
        }
        for (scheduled, mark) in f.observations.iter().map(|m| (false, m)).chain(
            f.scheduled
                .iter()
                .flat_map(|s| s.observations.iter().map(|m| (true, m))),
        ) {
            let label = mark.label.as_str();
            for (from, row) in mark.kernel.iter().enumerate() {
                for (to, rate) in row.iter().enumerate() {
                    emit(
                        if scheduled {
                            FlowField::BatchWeight { label, from, to }
                        } else {
                            FlowField::MarkRate { label, from, to }
                        },
                        rate,
                    )?;
                    emit(
                        FlowField::MarkWealth {
                            label,
                            scheduled,
                            from,
                            to,
                        },
                        &mark.wealth[from][to],
                    )?;
                }
            }
        }
        Ok(())
    }
}
