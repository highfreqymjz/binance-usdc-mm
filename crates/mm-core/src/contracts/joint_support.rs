//! Offline inspection of the active, compiled generator. Bounds on a field
//! inside the declared box are not bounds on paths leaving that box.
//!
//! For each mode and pure source theta, let b_e count the notification slots
//! created by physical edge e. Its predictable birth rate is sum(q_e b_e).
//! Bounding each enabled rate on the whole physical space, including disabled
//! edges in the sum, then maximizing over rows bounds that rate after escape.
//! Integrating a finite cap for a nonexplosive leg bounds expected births,
//! not a pathwise count ceiling. Likewise sum(q_e |w_e|) + |running reward|
//! bounds pre-receipt reward variation in expectation, excluding mark P&L.
//! For a capped logistic price feature the global range may be finite even
//! with Gaussian price support. Positive linear exposure to unbounded Hawkes
//! memory does not acquire a cap from the finite mesh or subcriticality.
use super::{ModelRelease, SupportDomain};
use crate::Result;
use crate::joint::{
    belief_qvi::{
        Affine, FlowSpec, HiddenHypothesis, JointLaw, JointMarkWealth, JointObservationMap,
        RiskBudget, enclosure::FieldEnclosure,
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
    /// All physical coordinates unbounded, all catalog modes and source theta.
    /// These are pointwise compensator caps, not error estimates or a claim
    /// of nonexplosion. Null means that the production bound was unavailable.
    pub escape_rate_caps: BTreeMap<&'a str, EscapeRateCaps>,
    pub truncated_axes: &'a [usize],
    pub physical_and_delivery_law: &'a JointLaw,
    pub mark_wealth: Option<&'a JointMarkWealth>,
    pub disposal_policy: Option<&'a crate::joint::qvi_runtime::JointExitContract>,
    pub risk_budgets: &'a [RiskBudget],
    pub initial_risk_resources: &'a [f64],
    pub observation_schema: &'a crate::observation::Schema,
    pub batch_labels: &'a BTreeMap<String, Option<String>>,
    pub observation_map: JointObservationMap,
    pub time_origin_ns: u64,
    pub initial_flow: &'a str,
}

#[derive(Debug, Serialize)]
pub struct EscapeRateCaps {
    pub delivery_slot_births_per_second: Option<f64>,
    /// Running cash and hidden physical jump variation; excludes continuous
    /// inventory mark-to-market, the selected receipt itself, and disposal.
    pub absolute_pre_receipt_reward_per_second: Option<f64>,
}

/// Structural classification of a public batch in a mode/flow. A declared
/// channel does not prove positive intensity, payload support or a posterior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ReceiptChannel {
    ConditioningOnly,
    PublicDelivery,
    ImmediateMark,
    Unsupported,
}

pub(super) fn receipt_channel(
    law: &JointLaw,
    mode: usize,
    flow: &FlowSpec,
    signature: &str,
    label: Option<&str>,
) -> ReceiptChannel {
    let kinds = crate::observation::kinds(signature);
    let Some(label) = label else {
        return if super::conditioning_only(kinds) {
            ReceiptChannel::ConditioningOnly
        } else {
            ReceiptChannel::Unsupported
        };
    };
    if flow.scheduled.is_some() {
        return ReceiptChannel::Unsupported;
    }
    let events = || {
        law.events_of(mode)
            .map(|(_, e)| e)
            .filter(|e| e.flow == flow.id)
    };
    // The parametric FIFO generates the public sweeps at run time
    // (`Model::live_sweep_jumps`), labelled `tb:v{bin}` (channel 0) and
    // `ts:v{bin}` (channel 1) over its own quantity bins, in its flow.
    let fifo_label = law.fifo.as_ref().is_some_and(|fifo| {
        fifo.flow == flow.id
            && [("tb:v", 0usize), ("ts:v", 1usize)].iter().any(|(prefix, channel)| {
                label
                    .strip_prefix(prefix)
                    .and_then(|bin| bin.parse::<usize>().ok())
                    .is_some_and(|bin| fifo.cells.get(*channel).is_some_and(|cells| bin < cells.len()))
            })
    });
    match kinds.split('+').filter(|k| *k == "trade").count() {
        1 if fifo_label || events().any(|e| e.public_label.as_deref() == Some(label)) => {
            ReceiptChannel::PublicDelivery
        }
        0 => {
            let mut rows = flow
                .observations
                .iter()
                .filter(|m| crate::joint::belief_qvi::observed_joint_label(&m.label) == label)
                .peekable();
            if rows.peek().is_some()
                && rows.all(|m| {
                    !events().any(|e| e.label == m.label)
                        && law
                            .other_events
                            .iter()
                            .any(|e| e.mode == mode && e.flow == flow.id && e.label == m.label)
                })
            {
                ReceiptChannel::ImmediateMark
            } else {
                ReceiptChannel::Unsupported
            }
        }
        _ => ReceiptChannel::Unsupported,
    }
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
        let kernel = a.joint_kernel(&a.joint);
        let flows_by_mode: Vec<Vec<&str>> = m
            .modes
            .iter()
            .map(|mode| mode.flows.iter().map(|f| f.id.as_str()).collect())
            .collect();
        let mut escape_rate_caps = BTreeMap::new();
        for &flow in flows_by_mode.iter().flatten() {
            escape_rate_caps
                .entry(flow)
                .or_insert_with(|| EscapeRateCaps {
                    delivery_slot_births_per_second: kernel
                        .global_delivery_slot_birth_rate(flow)
                        .map(|v| v.upper),
                    absolute_pre_receipt_reward_per_second: kernel
                        .global_abs_reward_rate(flow)
                        .map(|v| v.upper),
                });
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
            flows_by_mode,
            escape_rate_caps,
            physical_and_delivery_law: &a.joint.law,
            mark_wealth: a.joint.mark_wealth.as_ref(),
            disposal_policy: a.joint.exit.as_ref(),
            risk_budgets: &m.risk_budgets,
            initial_risk_resources: &self.risk_resources,
            observation_schema: &self.observation_schema,
            batch_labels: &self.batch_labels,
            observation_map: kernel.observation.into_owned(),
            time_origin_ns: a.time_origin_ns,
            initial_flow: &self.initial_flow,
        })
    }
}

impl ReleasedJointSupport<'_> {
    pub fn field_box(&self) -> &[Interval] {
        &self.field_box
    }

    /// Inspect every released batch signature for the chosen generator before
    /// guards. This includes flows other than the initial one. A public birth
    /// here is not evidence that a previously pending packet arrived.
    pub fn visit_receipt_channels(
        &self,
        mode: usize,
        flow: &str,
        mut visit: impl FnMut(&str, Option<&str>, ReceiptChannel) -> Result<()>,
    ) -> Result<()> {
        let f = self.flow(mode, flow)?;
        for (signature, label) in self.batch_labels {
            let label = label.as_deref();
            visit(
                signature,
                label,
                receipt_channel(self.physical_and_delivery_law, mode, f, signature, label),
            )?;
        }
        Ok(())
    }

    fn flow(&self, mode: usize, flow: &str) -> Result<&FlowSpec> {
        self.release
            .artifact
            .model
            .modes
            .get(mode)
            .and_then(|m| m.flows.iter().find(|f| f.id == flow))
            .ok_or_else(|| "flow absent from release mode".into())
    }

    /// Stream the raw compiled fields for one identified row, before guards
    /// and mark normalization. No state enumeration or solve is performed.
    pub fn visit_flow_fields(
        &self,
        mode: usize,
        flow: &str,
        mut visit: impl FnMut(FlowField<'_>, &Affine, FieldRange) -> Result<()>,
    ) -> Result<()> {
        let f = self.flow(mode, flow)?;
        let mut source_box = self.field_box.clone();
        source_box[..self.simplex_prefix].fill(Interval::point(0.0));
        let mut emit = |key, field: &Affine| {
            let source = match &key {
                FlowField::RunningWealth { theta } => Some(*theta),
                FlowField::HiddenRate { from, .. }
                | FlowField::HiddenWealth { from, .. }
                | FlowField::MarkRate { from, .. }
                | FlowField::BatchWeight { from, .. }
                | FlowField::MarkWealth { from, .. } => Some(*from),
                _ => None,
            };
            let explicit = source.filter(|i| *i < self.simplex_prefix);
            if let Some(i) = explicit {
                source_box[i] = Interval::point(1.0);
            }
            let range =
                if field.nonlinear.is_empty() && field.coefficients.iter().all(|&c| c == 0.0) {
                    FieldRange::ExactConstant(field.intercept)
                } else {
                    // The last pure theta is encoded by an all-zero prefix.
                    match field.enclose(if source.is_some() {
                        &source_box
                    } else {
                        &self.field_box
                    }) {
                        Ok(FieldEnclosure::Known(v)) => FieldRange::Enclosed(v),
                        Ok(FieldEnclosure::Unknown(reason)) => {
                            FieldRange::Unknown(format!("{reason:?}"))
                        }
                        Err(reason) => FieldRange::Unknown(reason),
                    }
                };
            if let Some(i) = explicit {
                source_box[i] = Interval::point(0.0);
            }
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
