//! A synthetic release built through the release path
//! (`contracts::ReleaseBuild::build`) with the parametric execution catalog:
//! one bid slot, 2-lot orders, inventory 0..=4 lots, carried by the mode.
//!
//! Every rate and reward below is invented so that the controller posts,
//! waits and cancels along the scenario of the tests; none is fitted to a
//! market and no decision it makes means anything about profit. Not
//! verified against any venue.
#![allow(dead_code)]
use mm_core::{
    contracts::{ModelRelease, ReleaseBuild, SupportDomain},
    engine::Config,
    joint::{
        belief_qvi::{Affine, FlowSpec, InterventionSpec, MarkedObservation, Reset, RiskBudget},
        compile::{
            AdverseSelection, AdverseSelectionReset, JointWealthAttachment, LocalPath, ModeSpec,
            Program,
        },
        control::Plan,
        parametric::{
            Catalog, CatalogMode, CommandKind, Execution, OrderPending, Price, SideState, Slot,
            Template, TemplateAction, TemplateCommand, WealthLink, execution_label,
        },
        qvi::{Domain, Options, State},
        qvi_runtime::{Binding, Feature, FeatureObservation},
        wealth::{FillLeg, LinearWealth, Liquidity},
    },
};
use std::collections::BTreeMap;

/// Feature axes (one hidden state, so no simplex coordinate).
pub const BID: usize = 0;
pub const SLOT: usize = 1;
pub const MARK: usize = 2;
pub const RISK: usize = 3;
pub const DIMENSION: usize = 4;
/// Base label of every private batch (receipts, fills, sends).
pub const PRIVATE: &str = "private";
/// Base label of every public batch.
pub const MARKET: &str = "market";
pub const ORDER_LOTS: i64 = 2;

/// Test-only adverse selection estimate name (no estimate exists).
pub const TEST_ESTIMATE: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

pub fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../examples/binance-service.json")).unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    config.contract.capabilities.post_only = true;
    config.contract.capabilities.cancel = true;
    config.fee_gate.adverse_selection = Some(neutral_adverse_selection());
    config
}
/// Test-only admission table: zero displacement for a join bid on any
/// touch (every spread shares one cell, one imbalance bin). Invented.
pub fn neutral_adverse_selection() -> mm_core::joint::adverse_selection::GateTable {
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};
    GateTable {
        estimate_sha256: TEST_ESTIMATE.into(),
        bins: GateBins {
            imbalance_permille: vec![],
            spread_cap: 1,
        },
        cells: vec![GateCell {
            side: 1,
            level_ticks: 0,
            spread_ticks: 1,
            imbalance_bin: 0,
            lower_millibp: 0,
        }],
    }
}
pub fn catalog() -> Catalog {
    Catalog {
        sides: vec![1],
        order_lots: vec![ORDER_LOTS],
        amend: false,
        minimum_inventory_lots: 0,
        maximum_inventory_lots: 4,
    }
}
pub fn c(v: f64) -> Affine {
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
/// Execution states one private batch can move the bid side to (an
/// order FSM step: send, receipt, fill, rejection, expiry; a send and its
/// immediate response arrive as one batch), with the inventory after it.
pub fn successors(mode: &CatalogMode) -> Vec<(i64, SideState)> {
    use mm_core::engine::CommandStatus::{Attempted, Prepared};
    let sent = match bid(mode) {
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
        SideState::Order {
            total_lots,
            filled_lots,
            pending:
                OrderPending::Amend {
                    new_total_lots,
                    status: Prepared,
                },
        } => Some(SideState::Order {
            total_lots,
            filled_lots,
            pending: OrderPending::Amend {
                new_total_lots,
                status: Attempted,
            },
        }),
        _ => None,
    };
    let mut next = step(mode);
    if let Some(sent) = sent {
        let mut attempted = mode.clone();
        attempted.sides[0].1 = sent;
        for s in step(&attempted) {
            if !next.contains(&s) {
                next.push(s);
            }
        }
    }
    next
}
fn step(mode: &CatalogMode) -> Vec<(i64, SideState)> {
    use CommandKind::{Amend, Cancel, Post};
    use mm_core::engine::CommandStatus::{Attempted, Prepared};
    let inventory = mode.inventory_lots;
    let mut next = Vec::new();
    let fills = |total: i64, filled: i64, partial: OrderPending, done: SideState| {
        (1..=total - filled)
            .map(|k| {
                let state = if filled + k < total {
                    SideState::Order {
                        total_lots: total,
                        filled_lots: filled + k,
                        pending: partial,
                    }
                } else {
                    done
                };
                (inventory + k, state)
            })
            .collect::<Vec<_>>()
    };
    match bid(mode) {
        SideState::Empty => {}
        SideState::Orphan(Post, _) => next.push((inventory, SideState::Empty)),
        SideState::Orphan(Amend, _) => next.push((inventory, SideState::Empty)),
        SideState::Orphan(Cancel, Prepared) => {
            next.push((inventory, SideState::Orphan(Cancel, Attempted)));
            next.push((inventory, SideState::Empty));
        }
        SideState::Orphan(Cancel, _) => next.push((inventory, SideState::Empty)),
        SideState::Order {
            total_lots,
            filled_lots,
            pending,
        } => {
            let order = |f: i64, p: OrderPending| SideState::Order {
                total_lots,
                filled_lots: f,
                pending: p,
            };
            match pending {
                OrderPending::Place(Prepared) => {
                    next.push((
                        inventory,
                        order(filled_lots, OrderPending::Place(Attempted)),
                    ));
                    next.push((inventory, SideState::Empty));
                }
                OrderPending::Place(_) => {
                    next.push((inventory, order(filled_lots, OrderPending::Resting)));
                    if filled_lots == 0 {
                        next.push((inventory, SideState::Empty));
                    }
                    next.extend(fills(
                        total_lots,
                        filled_lots,
                        pending,
                        SideState::Orphan(Post, Attempted),
                    ));
                }
                OrderPending::Resting => {
                    next.extend(fills(total_lots, filled_lots, pending, SideState::Empty));
                }
                OrderPending::Cancel(status) => {
                    if status == Prepared {
                        next.push((
                            inventory,
                            order(filled_lots, OrderPending::Cancel(Attempted)),
                        ));
                    } else {
                        next.push((inventory, SideState::Empty));
                    }
                    next.push((inventory, order(filled_lots, OrderPending::Resting)));
                    next.extend(fills(
                        total_lots,
                        filled_lots,
                        pending,
                        SideState::Orphan(Cancel, status),
                    ));
                }
                OrderPending::Amend {
                    status,
                    new_total_lots,
                } => {
                    if status == Prepared {
                        next.push((
                            inventory,
                            order(
                                filled_lots,
                                OrderPending::Amend {
                                    status: Attempted,
                                    new_total_lots,
                                },
                            ),
                        ));
                    }
                    if filled_lots < new_total_lots {
                        next.push((
                            inventory,
                            SideState::Order {
                                total_lots: new_total_lots,
                                filled_lots,
                                pending: OrderPending::Resting,
                            },
                        ));
                    } else if filled_lots == new_total_lots {
                        next.push((inventory, SideState::Empty));
                    }
                    if filled_lots < total_lots {
                        next.push((
                            inventory,
                            SideState::Order {
                                total_lots,
                                filled_lots,
                                pending: OrderPending::Resting,
                            },
                        ));
                    } else if filled_lots == total_lots {
                        next.push((inventory, SideState::Empty));
                    }
                    let possible_total = total_lots.max(new_total_lots);
                    for k in 1..=possible_total - filled_lots {
                        let state = if filled_lots + k < possible_total {
                            order(
                                filled_lots + k,
                                OrderPending::Amend {
                                    status,
                                    new_total_lots,
                                },
                            )
                        } else {
                            SideState::Orphan(Amend, status)
                        };
                        next.push((inventory + k, state));
                    }
                }
            }
        }
    }
    next
}
pub fn find(modes: &[CatalogMode], inventory: i64, state: SideState) -> Option<usize> {
    modes
        .iter()
        .position(|m| m.inventory_lots == inventory && bid(m) == state)
}
fn active(state: SideState) -> bool {
    matches!(state, SideState::Order { .. })
}
fn resting(filled_lots: i64) -> SideState {
    SideState::Order {
        total_lots: ORDER_LOTS,
        filled_lots,
        pending: OrderPending::Resting,
    }
}
fn placed() -> SideState {
    SideState::Order {
        total_lots: ORDER_LOTS,
        filled_lots: 0,
        pending: OrderPending::Place(mm_core::engine::CommandStatus::Prepared),
    }
}
fn cancelling(filled_lots: i64) -> SideState {
    SideState::Order {
        total_lots: ORDER_LOTS,
        filled_lots,
        pending: OrderPending::Cancel(mm_core::engine::CommandStatus::Prepared),
    }
}

/// Program whose modes are the catalog's. Posts are offered from an empty
/// bid at inventory 0 and 2; a cancel of a resting, unfilled bid at
/// inventory 2. A live order earns a synthetic running reward, so posting
/// now beats waiting, except a resting unfilled bid at inventory 2, which
/// costs one, so it is cancelled.
pub fn program(config: &Config) -> Program {
    let catalog = catalog();
    let modes = catalog.modes(config.contract.units().lot).unwrap();
    let tick_lot = config
        .contract
        .notional(config.contract.units().tick, config.contract.units().lot)
        .unwrap() as f64
        / 10_f64.powi(i32::from(config.contract.money_decimals));
    let mut specs = Vec::new();
    let mut templates = Vec::new();
    let mut wealth = Vec::new();
    for (m, mode) in modes.iter().enumerate() {
        // Public batches, and private ones that leave the execution as it
        // is, keep the mode.
        let mut observations = vec![
            MarkedObservation {
                label: MARKET.into(),
                kernel: vec![vec![c(0.2)]],
                wealth: vec![vec![c(0.0)]],
                reset: identity(m),
            },
            MarkedObservation {
                label: PRIVATE.into(),
                kernel: vec![vec![c(0.05)]],
                wealth: vec![vec![c(0.0)]],
                reset: identity(m),
            },
        ];
        for (inventory, state) in successors(mode) {
            let Some(destination) = find(&modes, inventory, state) else {
                continue;
            };
            let label = execution_label(PRIVATE, &modes[destination].name);
            // The complete fill of a resting order is booked through the
            // self-financing wealth compiler (its rate is the path weight).
            let complete = matches!(
                bid(mode),
                SideState::Order {
                    filled_lots: 0,
                    pending: OrderPending::Resting,
                    ..
                }
            ) && state == SideState::Empty;
            if complete {
                wealth.push(JointWealthAttachment {
                    mode: m,
                    flow: "keep".into(),
                    label: label.clone(),
                    wealth: LinearWealth {
                        tick_lot_value: tick_lot,
                        mark_axis: MARK,
                        inventory: modes.iter().map(|x| vec![x.inventory_lots]).collect(),
                    },
                    paths: vec![LocalPath {
                        source: 0,
                        destination: 0,
                        weight: c(0.2),
                        fills: vec![FillLeg {
                            liquidity: Some(Liquidity::Maker),
                            price_axis: Some(BID),
                            fee_rate: None,
                            side: 1,
                            lots: ORDER_LOTS,
                            price_ticks: 0.0,
                            fee: 0.0,
                        }],
                        settled_cash: 0.0,
                    }],
                });
            }
            if !observations
                .iter()
                .any(|existing: &MarkedObservation| existing.label == label)
            {
                observations.push(MarkedObservation {
                    label,
                    kernel: vec![vec![c(if complete { 0.0 } else { 0.2 })]],
                    wealth: vec![vec![c(0.0)]],
                    reset: identity(destination),
                });
            }
        }
        let mut interventions = Vec::new();
        let state = bid(mode);
        if state == SideState::Empty && [0, 2].contains(&mode.inventory_lots) {
            let destination = find(&modes, mode.inventory_lots, placed()).unwrap();
            interventions.push(InterventionSpec {
                id: "post".into(),
                plan: Plan::default(),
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
                        lots: ORDER_LOTS,
                    },
                    wealth_links: vec![],
                }],
            });
        }
        if state == resting(0) && mode.inventory_lots == 2 {
            let destination = find(&modes, 2, cancelling(0)).unwrap();
            interventions.push(InterventionSpec {
                id: "cancel".into(),
                plan: Plan::default(),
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
                id: "keep".into(),
                plan: Plan::default(),
                hidden_rates: vec![vec![c(0.0)]],
                hidden_wealth: vec![vec![c(0.0)]],
                drift: vec![c(0.0); DIMENSION],
                variance: vec![c(0.0); DIMENSION],
                wealth_rate: vec![c(if mode.inventory_lots == 2 && state == resting(0) {
                    -5.0
                } else if active(state) {
                    10.0
                } else {
                    0.0
                })],
                observations,
            }],
            interventions,
            terminal: vec![c(0.0)],
            resolved_boundary: None,
        });
    }
    // Every post links to the complete-fill path of the order it rests as.
    for template in &mut templates {
        if let TemplateAction::Post { .. } = template.commands[0].action {
            let inventory = modes[template.mode].inventory_lots;
            let rest = find(&modes, inventory, resting(0)).unwrap();
            let attachment = wealth.iter().find(|a| a.mode == rest).unwrap();
            template.commands[0].wealth_links = vec![WealthLink {
                mode: rest,
                flow: "keep".into(),
                label: attachment.label.clone(),
                path: 0,
                fill: 0,
            }];
        }
    }
    let n = modes.len();
    // Test-only: zero post-fill displacement for every complete fill.
    let adverse_selection = Some(AdverseSelection {
        estimate_sha256: TEST_ESTIMATE.into(),
        resets: wealth
            .iter()
            .map(|a| AdverseSelectionReset {
                mode: a.mode,
                flow: a.flow.clone(),
                label: a.label.clone(),
                side: 1,
                displacement_bp: 0.0,
            })
            .collect(),
    });
    Program {
        adverse_selection,
        execution: Some(Execution {
            maximum_slots: 1,
            templates,
            catalog: Some(catalog),
        }),
        identity: config.contract.identity.clone(),
        contract: Some(config.contract.clone()),
        feature_version: "test-catalog-v1".into(),
        observation_version: "test-catalog-v1".into(),
        calibration_version: "test-only-synthetic".into(),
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
        domain: Domain {
            axes: vec![
                vec![180.0, 220.0],
                vec![0.0, 220.0],
                vec![180.0, 220.0],
                vec![0.0, 1.0],
            ],
            modes: n,
            simplex_prefix: 0,
            maximum_nodes: 100_000,
        },
        numerical: Options {
            start: 0.0,
            end: 8.0,
            time_step: 0.5,
            maximum_steps: 1_000,
            maximum_actions: 10,
            maximum_branches: 100_000,
            cfl: 0.5,
        },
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
        baseline_action: "keep".into(),
        expires_ns: 1_000_000_000_000_000_000,
        maximum_review_seconds: 1.5,
        edge_wealth: vec![],
        edge_accounting: None,
        edge_taper: vec![],
        clock: None,
    }
}
/// Test-only error budget inputs: every declared term 1e-6 with a
/// description that says so. Not an estimate of anything.
pub fn test_only_errors() -> mm_core::joint::compile::ErrorEstimation {
    serde_json::from_value(serde_json::json!({
        "maximum_nodes": 1_000_000,
        "action_restriction": bound(),
        "belief_compression": bound(),
        "statistical": bound(),
        "structural": bound(),
        "event_tail": bound(),
    }))
    .unwrap()
}
fn bound() -> serde_json::Value {
    serde_json::json!({
        "money": 1e-6,
        "evidence_sha256": "e".repeat(64),
        "description": "test-only: synthetic catalog release",
    })
}
pub fn support() -> SupportDomain {
    SupportDomain {
        minimum_spread_ticks: 1,
        maximum_spread_ticks: 100,
        maximum_order_lots: ORDER_LOTS,
        maximum_inventory_lots: 4,
        minimum_reference: 900,
        maximum_reference: 1_100,
        minimum_official_mark: 900,
        maximum_official_mark: 1_100,
        max_step_seconds: 0.05,
        max_steps: 10_000,
        tolerance: 1e-6,
        maximum_money_projection_error: 1e-9,
    }
}
pub fn build(program: Program) -> mm_core::Result<ModelRelease> {
    let empty = catalog()
        .modes(1)
        .unwrap()
        .iter()
        .position(|m| m.inventory_lots == 0 && bid(m) == SideState::Empty)
        .unwrap();
    ReleaseBuild {
        program,
        initial: State {
            mode: empty,
            coordinates: vec![198.0, 0.0, 201.0, 1.0],
        },
        prior_evidence_hash: "a".repeat(64),
        calibration_evidence: None,
        risk_resources: vec![1.0],
        support: support(),
        batch_labels: BTreeMap::from([
            ("book_snapshot".into(), Some(MARKET.into())),
            ("mark+reference".into(), Some(MARKET.into())),
            ("receipt".into(), Some(PRIVATE.into())),
            ("fill".into(), Some(PRIVATE.into())),
            ("private/test+receipt".into(), Some(PRIVATE.into())),
            ("private/test+fill".into(), Some(PRIVATE.into())),
            ("health".into(), None),
        ]),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 10_000_000_000,
        recovery: None,
        observation_schema: None,
        errors: test_only_errors(),
    }
    .build()
}
/// Adds a second, command-free flow "idle" to the mode a post at
/// inventory 0 prepares (public and unchanged private batches only).
pub fn with_idle_flow(program: &mut Program) {
    let modes = catalog().modes(1).unwrap();
    let placed = find(&modes, 0, placed()).unwrap();
    let mut idle = program.modes[placed].flows[0].clone();
    idle.id = "idle".into();
    idle.observations.truncate(2);
    idle.wealth_rate = vec![c(0.0)];
    program.modes[placed].flows.push(idle);
}
