//! A posting release template built from recorded data (audit A8): one
//! bid slot on the parametric execution catalog, features `BestBid`,
//! `SlotPrice`, `MarkPrice` and one path-risk budget, inventory in the
//! mode, post and cancel templates. The output is a
//! [`release_calibration::Plan`](crate::release_calibration::Plan) for
//! `calibrate-release`, which then fits the mark diffusion on an exported
//! dataset and writes the adverse selection displacement of every own
//! fill from the estimate; `build-release` estimates the numerical errors.
//!
//! Where each number comes from:
//! - the complete-fill intensity of a resting join bid: the replayed fill
//!   intensity of hypothetical join bids in the adverse selection estimate
//!   ([`crate::passive_replay::fill_intensity`]): an upper bound of a real
//!   order's (no own queue position, no impact);
//! - the rates of the own order's other transitions (send, acknowledgement,
//!   cancel acknowledgement): declared priors in the input, no data (public
//!   data has no own orders, audit D2);
//! - public and private batch rates: declared in the input;
//! - no running reward: an order earns only through its fill, valued with
//!   the contract's maker fee against the displaced mark;
//! - the mark diffusion is fitted and reported; it enters the model only
//!   with `apply_mark_diffusion`.
//!
//! Restrictions, stated rather than hidden: orders are one lot, and a fill
//! is only modelled from a resting, unfilled order (a fill before the
//! acknowledgement or during a cancel has rate 0, so it is reported as
//! unsupported and the model stops adding risk); bid side only; no amend or
//! reduce templates (the catalog does not support them yet); the value
//! function's time axis is the declared `numerical` horizon, not aligned to
//! the WAL clock (audit A8 time axis).
use crate::Result;
use mm_core::{
    contracts::{Contract, ReleaseBuild, SupportDomain},
    joint::{
        belief_qvi::{Affine, FlowSpec, InterventionSpec, MarkedObservation, Reset, RiskBudget},
        compile::{ErrorEstimation, JointWealthAttachment, LocalPath, ModeSpec, Program},
        control::Plan as ControlPlan,
        parametric::{
            Catalog, CatalogMode, CommandKind, Execution, OrderPending, Price, SideState, Slot,
            Template, TemplateAction, TemplateCommand, WealthLink, execution_label,
        },
        qvi::{Domain, Options, State},
        qvi_runtime::{Binding, Feature, FeatureObservation},
        wealth::{FillLeg, LinearWealth, Liquidity},
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const BID: usize = 0;
pub const SLOT: usize = 1;
pub const MARK: usize = 2;
pub const RISK: usize = 3;
const DIMENSION: usize = 4;
pub const PRIVATE: &str = "private";
pub const MARKET: &str = "market";
pub const FLOW: &str = "keep";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateInput {
    pub contract: Contract,
    pub maximum_inventory_lots: i64,
    /// Rate (per second) of public batches (label `market`).
    pub market_batch_rate: f64,
    /// Rate of private batches that leave the execution as it is.
    pub private_batch_rate: f64,
    /// Prior rate of each own-order transition other than a fill (send,
    /// acknowledgement, cancel acknowledgement, rejection). No data.
    pub own_transition_prior_rate: f64,
    /// Axes of the value domain in ticks: bid, slot price, mark.
    pub bid_axis: Vec<f64>,
    pub slot_axis: Vec<f64>,
    pub mark_axis: Vec<f64>,
    pub numerical: Options,
    pub maximum_nodes: usize,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    pub support: SupportDomain,
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub maximum_market_age_ns: u64,
    pub errors: ErrorEstimation,
    /// Initial coordinates (bid, slot, mark, risk) of the flat book.
    pub initial_coordinates: Vec<f64>,
    pub holdout_fraction: f64,
    /// Write the fitted mark drift/variance into every mode. Off: the fit
    /// is only reported (a Brownian mark is a poor fit of a mark that
    /// changes about once a second, and an outward drift at the edge of a
    /// truncated mark axis leaves the value unsupported there).
    #[serde(default)]
    pub apply_mark_diffusion: bool,
}

fn c(v: f64) -> Affine {
    Affine {
        intercept: v,
        coefficients: vec![0.0; DIMENSION],
        nonlinear: vec![],
    }
}
fn identity(mode: usize) -> Reset {
    Reset {
        couplings: vec![],
        mode,
        scale: vec![1.0; DIMENSION],
        shift: vec![0.0; DIMENSION],
    }
}
fn bid(mode: &CatalogMode) -> SideState {
    mode.sides[0].1
}
const LOTS: i64 = 1;
fn resting() -> SideState {
    SideState::Order {
        total_lots: LOTS,
        filled_lots: 0,
        pending: OrderPending::Resting,
    }
}
fn placed() -> SideState {
    SideState::Order {
        total_lots: LOTS,
        filled_lots: 0,
        pending: OrderPending::Place(mm_core::engine::CommandStatus::Prepared),
    }
}
fn cancelling() -> SideState {
    SideState::Order {
        total_lots: LOTS,
        filled_lots: 0,
        pending: OrderPending::Cancel(mm_core::engine::CommandStatus::Prepared),
    }
}

/// Execution states one private batch moves the bid to, with the
/// inventory after it and whether it is a fill.
fn successors(mode: &CatalogMode) -> Vec<(i64, SideState, bool)> {
    use CommandKind::{Cancel, Post};
    use mm_core::engine::CommandStatus::{Attempted, Prepared};
    let inventory = mode.inventory_lots;
    let mut next = Vec::new();
    let mut step = |state: SideState| match state {
        SideState::Empty => {}
        SideState::Orphan(Post, _) => next.push((inventory, SideState::Empty, false)),
        SideState::Orphan(Cancel, Prepared) => {
            next.push((inventory, SideState::Orphan(Cancel, Attempted), false));
            next.push((inventory, SideState::Empty, false));
        }
        SideState::Orphan(Cancel, _) => next.push((inventory, SideState::Empty, false)),
        SideState::Order {
            total_lots,
            filled_lots,
            pending,
        } => {
            let order = |p: OrderPending| SideState::Order {
                total_lots,
                filled_lots,
                pending: p,
            };
            match pending {
                OrderPending::Place(Prepared) => {
                    next.push((inventory, order(OrderPending::Place(Attempted)), false));
                    next.push((inventory, SideState::Empty, false));
                }
                OrderPending::Place(_) => {
                    next.push((inventory, order(OrderPending::Resting), false));
                    next.push((inventory, SideState::Empty, false));
                    next.push((inventory + LOTS, SideState::Orphan(Post, Attempted), true));
                }
                OrderPending::Resting => {
                    next.push((inventory + LOTS, SideState::Empty, true));
                }
                OrderPending::Cancel(status) => {
                    if status == Prepared {
                        next.push((inventory, order(OrderPending::Cancel(Attempted)), false));
                    } else {
                        next.push((inventory, SideState::Empty, false));
                    }
                    next.push((inventory, order(OrderPending::Resting), false));
                    next.push((inventory + LOTS, SideState::Orphan(Cancel, status), true));
                }
            }
        }
    };
    let state = bid(mode);
    step(state);
    // A send and its immediate response may arrive as one batch.
    let sent = match state {
        SideState::Order {
            total_lots,
            filled_lots,
            pending: OrderPending::Place(Prepared),
        } => Some(SideState::Order {
            total_lots,
            filled_lots,
            pending: OrderPending::Place(Attempted),
        }),
        SideState::Order {
            total_lots,
            filled_lots,
            pending: OrderPending::Cancel(Prepared),
        } => Some(SideState::Order {
            total_lots,
            filled_lots,
            pending: OrderPending::Cancel(Attempted),
        }),
        _ => None,
    };
    if let Some(s) = sent {
        step(s);
    }
    let mut unique = Vec::new();
    for x in next {
        if !unique.contains(&x) {
            unique.push(x);
        }
    }
    unique
}

/// The template plan: `fill_rate` is the complete-fill intensity of a
/// resting join bid (per second), `estimate_sha256` names where it came
/// from.
pub fn template(input: &TemplateInput, fill_rate: f64) -> Result<crate::release_calibration::Plan> {
    if !(fill_rate.is_finite() && fill_rate >= 0.0)
        || input.maximum_inventory_lots < LOTS
        || input.initial_coordinates.len() != DIMENSION
    {
        return Err("invalid release template input".into());
    }
    let catalog = Catalog {
        sides: vec![1],
        order_lots: vec![LOTS],
        minimum_inventory_lots: 0,
        maximum_inventory_lots: input.maximum_inventory_lots,
    };
    let contract = &input.contract;
    let modes = catalog.modes(contract.units().lot)?;
    let find = |inventory: i64, state: SideState| {
        modes
            .iter()
            .position(|m| m.inventory_lots == inventory && bid(m) == state)
    };
    let tick_lot = contract.notional(contract.units().tick, contract.units().lot)? as f64
        / 10_f64.powi(i32::from(contract.money_decimals));
    let mut specs = Vec::new();
    let mut templates = Vec::new();
    let mut wealth = Vec::new();
    let mut targets = Vec::new();
    for (m, mode) in modes.iter().enumerate() {
        let mut observations = vec![
            MarkedObservation {
                label: MARKET.into(),
                kernel: vec![vec![c(input.market_batch_rate)]],
                wealth: vec![vec![c(0.0)]],
                reset: identity(m),
            },
            MarkedObservation {
                label: PRIVATE.into(),
                kernel: vec![vec![c(input.private_batch_rate)]],
                wealth: vec![vec![c(0.0)]],
                reset: identity(m),
            },
        ];
        for (inventory, state, fill) in successors(mode) {
            let Some(destination) = find(inventory, state) else {
                continue;
            };
            let label = execution_label(PRIVATE, &modes[destination].name);
            let complete = fill && bid(mode) == resting();
            if complete {
                wealth.push(JointWealthAttachment {
                    mode: m,
                    flow: FLOW.into(),
                    label: label.clone(),
                    wealth: LinearWealth {
                        tick_lot_value: tick_lot,
                        mark_axis: MARK,
                        inventory: modes.iter().map(|x| vec![x.inventory_lots]).collect(),
                    },
                    paths: vec![LocalPath {
                        source: 0,
                        destination: 0,
                        weight: c(fill_rate),
                        fills: vec![FillLeg {
                            liquidity: Some(Liquidity::Maker),
                            price_axis: Some(BID),
                            fee_rate: None,
                            side: 1,
                            lots: LOTS,
                            price_ticks: 0.0,
                            fee: 0.0,
                        }],
                        settled_cash: 0.0,
                    }],
                });
                targets.push(crate::release_calibration::AdverseSelectionTarget {
                    mode: m,
                    flow: FLOW.into(),
                    label: label.clone(),
                    side: 1,
                    level_ticks: 0,
                });
            }
            // A fill other than of a resting order is not modelled (rate 0).
            let rate = if complete || fill {
                0.0
            } else {
                input.own_transition_prior_rate
            };
            if observations.iter().any(|o| o.label == label) {
                continue;
            }
            observations.push(MarkedObservation {
                label,
                kernel: vec![vec![c(rate)]],
                wealth: vec![vec![c(0.0)]],
                reset: identity(destination),
            });
        }
        let mut interventions = Vec::new();
        let state = bid(mode);
        if state == SideState::Empty && mode.inventory_lots + LOTS <= input.maximum_inventory_lots {
            let destination = find(mode.inventory_lots, placed()).ok_or("placed mode missing")?;
            interventions.push(InterventionSpec {
                id: "post".into(),
                plan: ControlPlan::default(),
                reset: identity(destination),
                wealth: c(0.0),
            });
            templates.push(Template {
                mode: m,
                action_id: "post".into(),
                commands: vec![TemplateCommand {
                    action: TemplateAction::Post {
                        side: 1,
                        price: Price {
                            axis: BID,
                            offset_ticks: 0,
                        },
                        lots: LOTS,
                    },
                    wealth_links: vec![],
                }],
            });
        }
        if state == resting() {
            let destination =
                find(mode.inventory_lots, cancelling()).ok_or("cancelling mode missing")?;
            interventions.push(InterventionSpec {
                id: "cancel".into(),
                plan: ControlPlan::default(),
                reset: identity(destination),
                wealth: c(0.0),
            });
            templates.push(Template {
                mode: m,
                action_id: "cancel".into(),
                commands: vec![TemplateCommand {
                    action: TemplateAction::Cancel {
                        slot: Slot { side: 1, index: 0 },
                    },
                    wealth_links: vec![],
                }],
            });
        }
        specs.push(ModeSpec {
            resource_rank: 10 - mode.commands() as u64,
            flows: vec![FlowSpec {
                scheduled: None,
                id: FLOW.into(),
                plan: ControlPlan::default(),
                hidden_rates: vec![vec![c(0.0)]],
                hidden_wealth: vec![vec![c(0.0)]],
                drift: vec![c(0.0); DIMENSION],
                variance: vec![c(0.0); DIMENSION],
                wealth_rate: vec![c(0.0)],
                observations,
            }],
            interventions,
            terminal: vec![c(0.0)],
            resolved_boundary: None,
        });
    }
    for template in &mut templates {
        if let TemplateAction::Post { .. } = template.commands[0].action {
            let inventory = modes[template.mode].inventory_lots;
            let rest = find(inventory, resting()).ok_or("resting mode missing")?;
            let attachment = wealth
                .iter()
                .find(|a| a.mode == rest)
                .ok_or("resting fill path missing")?;
            template.commands[0].wealth_links = vec![WealthLink {
                mode: rest,
                flow: FLOW.into(),
                label: attachment.label.clone(),
                path: 0,
                fill: 0,
            }];
        }
    }
    let n = modes.len();
    let empty = find(0, SideState::Empty).ok_or("flat mode missing")?;
    let program = Program {
        execution: Some(Execution {
            maximum_slots: 1,
            templates,
            catalog: Some(catalog),
        }),
        identity: contract.identity.clone(),
        contract: Some(contract.clone()),
        feature_version: "catalog-bid-v1".into(),
        observation_version: "catalog-bid-v1".into(),
        calibration_version: "template".into(),
        dimension: DIMENSION,
        hidden_states: 1,
        modes: specs,
        risk_budgets: vec![RiskBudget {
            axis: RISK,
            terminal_loss: vec![vec![c(0.0)]; n],
            minimum: 0.0,
            maximum: 1.0,
        }],
        memory: vec![],
        joint_wealth: wealth,
        adverse_selection: None,
        domain: Domain {
            axes: vec![
                input.bid_axis.clone(),
                input.slot_axis.clone(),
                input.mark_axis.clone(),
                vec![0.0, 1.0],
            ],
            modes: n,
            simplex_prefix: 0,
            maximum_nodes: input.maximum_nodes,
        },
        numerical: input.numerical.clone(),
        refinement: None,
        binding: Binding {
            features: vec![
                Feature::BestBid,
                Feature::SlotPrice { side: 1, index: 0 },
                Feature::MarkPrice,
                Feature::RiskBudget { index: 0 },
            ],
            mode_signatures: modes.iter().map(|m| m.signature.clone()).collect(),
            observation: vec![
                FeatureObservation::Conditioned,
                FeatureObservation::Conditioned,
                FeatureObservation::Conditioned,
                FeatureObservation::Predicted { tolerance: 0.0 },
            ],
        },
        baseline_action: FLOW.into(),
        expires_ns: input.expires_ns,
        maximum_review_seconds: input.maximum_review_seconds,
    };
    let build = ReleaseBuild {
        program,
        initial: State {
            mode: empty,
            coordinates: input.initial_coordinates.clone(),
        },
        prior_evidence_hash: "0".repeat(64),
        risk_resources: vec![1.0],
        support: input.support.clone(),
        batch_labels: input.batch_labels.clone(),
        initial_flow: FLOW.into(),
        maximum_market_age_ns: input.maximum_market_age_ns,
        recovery: None,
        errors: input.errors.clone(),
        observation_schema: None,
    };
    Ok(crate::release_calibration::Plan {
        template: build,
        holdout_fraction: input.holdout_fraction,
        diffusion: vec![crate::release_calibration::DiffusionTarget {
            feature: MARK,
            apply_to: if input.apply_mark_diffusion {
                (0..n).map(|m| (m, FLOW.to_string())).collect()
            } else {
                vec![]
            },
        }],
        hawkes: None,
        latency: vec![],
        observed: None,
        adverse_selection: Some(crate::release_calibration::AdverseSelectionPlan {
            resets: targets,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> TemplateInput {
        let shadow: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/kraken-shadow.json")).unwrap();
        let mut contract: Contract =
            serde_json::from_value(shadow["core"]["contract"].clone()).unwrap();
        contract.capabilities.post_only = true;
        contract.capabilities.cancel = true;
        contract.fee_schedule = Some(
            serde_json::from_value(serde_json::json!({
                "venue": "kraken", "instrument": "PF_XBTUSD",
                "account": contract.identity.account, "source": "test-only",
                "version": 1, "effective_ms": 1, "expires_ms": null,
                "maker_fee_millibp": 2000, "taker_fee_millibp": 5000,
                "fee_currency": "USD", "eligible": false, "rounding_scale": 8
            }))
            .unwrap(),
        );
        let bound = |d: &str| serde_json::json!({"money": 1e-4, "evidence_sha256": "e".repeat(64), "description": d});
        serde_json::from_value(serde_json::json!({
            "contract": contract,
            "maximum_inventory_lots": 2,
            "market_batch_rate": 1.0, "private_batch_rate": 1.0,
            "own_transition_prior_rate": 2.0,
            "bid_axis": [60000.0, 80000.0], "slot_axis": [0.0, 80000.0],
            "mark_axis": [60000.0, 80000.0],
            "numerical": {"start": 0.0, "end": 2.0, "time_step": 0.5, "maximum_steps": 10000,
                "maximum_actions": 10, "maximum_branches": 1000000, "cfl": 0.5},
            "maximum_nodes": 200000, "expires_ns": 1u64 << 62, "maximum_review_seconds": 1.0,
            "support": {"minimum_spread_ticks": 1, "maximum_spread_ticks": 100,
                "maximum_order_lots": 1, "maximum_inventory_lots": 2,
                "minimum_reference": 60000, "maximum_reference": 80000,
                "minimum_official_mark": 60000, "maximum_official_mark": 80000,
                "max_step_seconds": 0.05, "max_steps": 100000, "tolerance": 1e-6,
                "maximum_money_projection_error": 1e-9},
            "batch_labels": {"book_delta": "market", "fill": "private"},
            "maximum_market_age_ns": 3_000_000_000u64,
            "errors": {"maximum_nodes": 2000000, "action_restriction": bound("test-only"),
                "belief_compression": bound("test-only"), "statistical": bound("test-only"),
                "structural": bound("test-only"), "event_tail": bound("test-only")},
            "initial_coordinates": [68879.0, 0.0, 68852.0, 1.0],
            "holdout_fraction": 0.3
        }))
        .unwrap()
    }

    // The template has post and cancel templates on the catalog, books
    // adverse selection on every complete fill, and builds into a posting
    // release once the estimate's displacement is written (synthetic
    // numbers: says nothing about profit; not verified against a venue).
    #[test]
    fn the_catalog_template_builds_a_posting_release_with_adverse_selection() {
        let plan = template(&input(), 0.08).unwrap();
        let program = &plan.template.program;
        let templates = &program.execution.as_ref().unwrap().templates;
        assert!(templates.iter().any(|t| t.action_id == "post"));
        assert!(templates.iter().any(|t| t.action_id == "cancel"));
        let targets = &plan.adverse_selection.as_ref().unwrap().resets;
        assert_eq!(targets.len(), program.joint_wealth.len());
        assert!(!targets.is_empty());
        // Without the estimate the release is refused.
        assert!(plan.template.clone().build().is_err());
        let mut samples: Vec<_> = (0..300)
            .map(|i| crate::release_calibration::tests::sample(1, i * 50, -2.0))
            .collect();
        samples.push(crate::release_calibration::tests::sample(2, 0, 1.0));
        let bytes = crate::release_calibration::tests::estimate(&samples);
        let (adverse, _) = crate::release_calibration::adverse_selection_resets(
            plan.adverse_selection.as_ref().unwrap(),
            &bytes,
        )
        .unwrap();
        let mut build = plan.template.clone();
        build.program.adverse_selection = Some(adverse);
        let release = build.build().unwrap();
        assert!(release.artifact.unknown_value_errors().is_empty());
        assert!(release.artifact.adverse_selection_sha256.is_some());
        // Replayed flat-book decisions: the gate never posts more often
        // than the same decision without the error margin.
        let lines = [
            serde_json::json!({"c": 1, "w": 1_000_000_000u64, "r": {"feed": "book_snapshot",
                "product_id": "PF_XBTUSD", "timestamp": 1000, "seq": 1,
                "bids": [{"price": 68879.0, "qty": 1.0}], "asks": [{"price": 68880.0, "qty": 1.0}]}}),
            serde_json::json!({"c": 1, "w": 1_100_000_000u64, "r": {"feed": "ticker",
                "product_id": "PF_XBTUSD", "time": 1100, "markPrice": 68879.5}}),
            serde_json::json!({"c": 1, "w": 1_200_000_000u64, "r": {"feed": "book",
                "product_id": "PF_XBTUSD", "side": "buy", "seq": 2, "price": 68878.0,
                "qty": 1.0, "timestamp": 1200}}),
        ]
        .map(|v| v.to_string())
        .join("\n");
        let report = crate::passive_replay::release_decisions(
            std::io::Cursor::new(lines),
            "PF_XBTUSD",
            1.0,
            &release,
            BID,
            MARK,
            1_000,
        )
        .unwrap();
        assert_eq!(report.decisions, 1);
        assert_eq!(report.unsupported, 0);
        assert!(report.posts <= report.posts_without_error_margin);
        assert!(report.epsilon_a.is_some());
    }
}
