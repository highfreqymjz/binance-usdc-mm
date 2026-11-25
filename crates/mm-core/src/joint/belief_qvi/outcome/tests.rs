use super::*;
use crate::engine::CommandStatus;
use crate::joint::{
    hawkes::{Channel, EventKind, MarkBin, MarkContext, MarkLaw, Parameters},
    market::OrderKey,
    parametric::{CatalogCommand, CatalogMode, CatalogOrderRef, OrderPending, SideState},
};

const STEP_NS: u64 = 250_000_000;
const TICK: i64 = 5; // price atoms per tick
const LOT: i64 = 4; // quantity atoms per lot
const LIMIT: i64 = 500;

fn field(intercept: f64) -> Affine {
    Affine {
        intercept,
        coefficients: vec![0.0; 2],
        nonlinear: vec![],
    }
}

struct Fixture {
    model: Model,
    law: JointLaw,
    propagation: Propagation,
    mark: JointMarkWealth,
    order: JointOrderBinding,
    root: JointPosterior,
}

impl Fixture {
    fn release(cancel_in_flight: bool, maximum_branches: usize) -> (Model, JointLaw) {
        let marks = MarkLaw {
            bins: vec![MarkBin {
                lower: 1,
                upper: 1,
                offset: 0,
                probability: 0.5,
            }],
            tail_start: 2,
            tail_probability: 0.5,
            tail_success: 0.5,
            tail_offset: 0,
        };
        // cap * logistic(0) * P(Q=1) = 2 * 1/2 * 1/2 per second.
        let mut rate = field(0.0);
        rate.nonlinear.push(Nonlinear::HawkesMark {
            weight: 0.5,
            parameters: crate::joint::shared::Shared::new(Parameters {
                beta: vec![1.0],
                excitation: vec![vec![vec![0.0]]],
                channels: vec![Channel {
                    kind: EventKind::ConsumeBid,
                    cap: 2.0,
                    weights: vec![0.0],
                    mark_scale: 1.0,
                    marks: marks.clone(),
                }],
            }),
            features: vec![field(1.0)],
            memory_axes: vec![vec![1]],
            channel: 0,
            mark: None,
            context: MarkContext { bounds: vec![None] },
            cache: Default::default(),
        });
        let sweep = MarkedObservation {
            label: "sell-one".into(),
            kernel: vec![vec![rate]].into(),
            // Self-financing one-lot buy at 100 ticks, marked at 98 ticks.
            wealth: vec![vec![field(-2.0)]].into(),
            reset: Reset {
                mode: 1,
                scale: vec![1.0; 2],
                shift: vec![-5.0, 0.5],
                couplings: vec![],
            },
        };
        let mode = |observations| {
            let mut decay = field(0.0);
            decay.coefficients[1] = -1.0;
            Mode {
                resource_rank: 0,
                interventions: vec![],
                terminal: vec![field(0.0)],
                resolved_boundary: None,
                flows: vec![FlowSpec {
                    id: "keep".into(),
                    scheduled: None,
                    hidden_rates: vec![vec![field(0.0)]],
                    hidden_wealth: vec![vec![field(0.0)]],
                    drift: vec![field(0.0), decay],
                    variance: vec![field(0.0); 2],
                    factors: vec![],
                    wealth_rate: vec![field(0.0)],
                    observations,
                }],
            }
        };
        let model = Model {
            identity: Identity {
                venue: "fixture".into(),
                account: "fixture".into(),
                instrument: "fixture".into(),
                settlement_currency: "atoms".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            execution_hash: None,
            feature_version: "f".into(),
            observation_version: "o".into(),
            calibration_version: "c".into(),
            hidden_states: 1,
            hypotheses: vec![],
            dimension: 2,
            modes: vec![mode(vec![sweep]).into(), mode(vec![]).into()],
            risk_budgets: vec![],
            truncated_axes: vec![],
        };
        let descriptor = CatalogCommand {
            action: CatalogCommandAction::Cancel {
                order: CatalogOrderRef::Active { side: 1, index: 0 },
                side: 1,
                generation_offset: 0,
            },
            status: CommandStatus::Attempted,
            after_ack: vec![],
        };
        let catalog = [0, 1]
            .into_iter()
            .map(|filled_lots| CatalogMode {
                name: format!("bid-{filled_lots}"),
                signature: format!("bid-{filled_lots}"),
                inventory_lots: filled_lots,
                sides: vec![(
                    1,
                    SideState::Order {
                        total_lots: 3,
                        filled_lots,
                        reduce_only: false,
                        pending: if cancel_in_flight {
                            OrderPending::Cancel(CommandStatus::Attempted)
                        } else {
                            OrderPending::Resting
                        },
                    },
                )],
                commands: cancel_in_flight
                    .then(|| descriptor.clone())
                    .into_iter()
                    .collect(),
            })
            .collect();
        let law = JointLaw {
            schema: JOINT_LAW_SCHEMA,
            catalog,
            frontier: vec![],
            lot_atoms: LOT,
            maximum_branches,
            maximum_observations: 8,
            maximum_pending: 2,
            maximum_sweep_jump_error: 1e-9,
            intensity_scales: vec![],
            sweep_masses: vec![],
            sweep_marks: vec![marks],
            path_risk: None,
            request_headroom_axis: None,
            events: vec![PhysicalEventBinding {
                mode: 0,
                flow: "keep".into(),
                label: "sell-one".into(),
                sweep: Some(SweepQuantity {
                    channel: 0,
                    side: -1,
                    lower: 1,
                    upper: Some(1),
                }),
                public_label: Some("sell".into()),
                completion: None,
                fill_legs: vec![NotificationLeg {
                    slot: 0,
                    command: None,
                    quantity_atoms: LOT,
                    price_offset_atoms: 0,
                }],
                destination_slots: vec![Some(0)],
                destination_commands: cancel_in_flight.then_some(Some(0)).into_iter().collect(),
                effect_guard: cancel_in_flight
                    .then_some((0, CommandEffect::NotEffective))
                    .into_iter()
                    .collect(),
                priority_guard: vec![],
                price_guard: vec![],
            }].into(),
            other_events: Default::default(),
            interventions: Default::default(),
            local_execution: Default::default(),
            command_activations: (0..2)
                .filter(|_| cancel_in_flight)
                .map(|mode| CommandActivationBinding {
                    mode,
                    command: 0,
                    price_guard: vec![],
                    rates_per_theta: vec![1.0],
                })
                .collect(),
            order_price_fields: vec![vec![field(100.0)]; 2],
            command_price_fields: vec![vec![None; usize::from(cancel_in_flight)]; 2],
            delivery: NotificationLaw {
                provenance: crate::joint::belief_qvi::LawProvenance::NotIdentified { reason: "analytical fixture".into() },
                physical_calibration_sha256: "b".repeat(64),
                private_echo_policy: PrivateEchoPolicy::Reject,
                private_sizes: vec![NotificationSize {
                    quantity_atoms: None,
                    weight: 1.0,
                }],
                hypotheses: vec![NotificationPhases {
                    initial: vec![1.0],
                    transitions: vec![vec![0.0]],
                    public_rates: vec![0.0],
                    private_rates: vec![0.0],
                }],
            },
            cache: Default::default(),
        };
        (model, law)
    }

    fn new(cancel_in_flight: bool, maximum_branches: usize) -> Result<Self> {
        let (model, law) = Self::release(cancel_in_flight, maximum_branches);
        let order = JointOrderBinding {
            key: JointOrderIdentity::Canonical(OrderKey {
                id: 7,
                generation: 3,
            }),
            side: 1,
            price_atoms: Some(LIMIT),
        };
        model.validate()?;
        let root = model.joint_prior(
            &law,
            State {
                mode: 0,
                coordinates: vec![103.0, 0.0],
            },
            ThetaMeasure::new(vec![1.0])?,
            None,
            2.0,
            JointExecutionInitial {
                order_keys: vec![Some(order.clone())],
                order_priority: vec![Some(0)],
                next_priority: 1,
                commands: cancel_in_flight
                    .then(|| JointCommandBinding {
                        identity: JointCommandIdentity::Canonical(9),
                        target: Some(order.clone()),
                        result: None,
                    })
                    .into_iter()
                    .collect(),
                command_effects: cancel_in_flight
                    .then_some(CommandEffect::NotEffective)
                    .into_iter()
                    .collect(),
            },
        )?;
        Ok(Self {
            model,
            law,
            root,
            order,
            propagation: Propagation {
                maximum_step: 0.25,
                maximum_steps: 4,
                tolerance: 1e-9,
            },
            mark: JointMarkWealth {
                mark_axis: 0,
                tick_lot_value: 1.0,
            },
        })
    }

    fn kernel(&self) -> JointKernel<'_> {
        JointKernel {
            model: &self.model,
            law: &self.law,
            propagation: &self.propagation,
            maximum_review_seconds: 1.0,
            mark_wealth: Some(&self.mark),
            version_cache: None,
            observation: std::borrow::Cow::Owned(JointObservationMap {
                tick_axes: vec![],
                source_axes: vec![JointSourceAxes {
                    label: "public:sell".into(),
                    axes: vec![],
                }],
                clock_axes: vec![],
                direct_axes: vec![],
                order_relative_axes: vec![],
                quote_edges: vec![],
            }),
        }
    }
    fn outcome(&self, steps: u64) -> Result<JointOutcome> {
        self.kernel()
            .order_outcome(&self.root, &self.order, "keep", STEP_NS * steps, TICK)
    }
}

fn assert_mass(actual: f64, expected: f64) {
    assert!((actual - expected).abs() <= 1e-12, "{actual} vs {expected}");
}

#[test]
fn keep_partial_sweep_joins_fill_mark_and_wealth() -> Result<()> {
    let f = Fixture::new(false, 8)?;
    let out = f.outcome(1)?;
    assert_eq!(out.step_end_times, [2.25]);
    assert_eq!(out.order, f.order);
    let fill = -(-0.125_f64).exp_m1();
    assert_mass(out.fill_probability, fill);
    assert_eq!(out.conditional_markout_ticks, Some(-2.0));
    assert_eq!(out.numerical_error_upper, None);
    assert_eq!(out.cells.len(), 2);
    let cell = |step| {
        out.cells
            .iter()
            .find(|c| c.path.first_fill_step == step)
            .unwrap()
    };
    let hit = cell(Some(1));
    assert_eq!(hit.path.filled_atoms, LOT);
    assert_eq!(
        hit.path.fill_price_times_quantity_atoms,
        i128::from(LOT * LIMIT)
    );
    assert_eq!(hit.path.cancel_effect_step, None);
    assert_eq!(hit.branch.order_keys, [Some(f.order.clone())]);
    assert_eq!(
        (

            hit.branch.state.coordinates[0],
            hit.inventory_lots,
            hit.branch.accrued_wealth
        ),
        (98.0, 1, -2.0)
    );
    assert_mass(hit.branch.mass, fill);
    let miss = cell(None);
    assert_mass(miss.branch.mass, 1.0 - fill);
    assert_eq!(miss.path, OrderPath::default());
    assert_eq!(
        (

            miss.branch.state.coordinates[0],
            miss.inventory_lots,
            miss.branch.accrued_wealth
        ),
        (103.0, 0, 0.0)
    );
    Ok(())
}

#[test]
fn pending_cancel_races_fill_until_physical_effect() -> Result<()> {
    let f = Fixture::new(true, 8)?;
    let out = f.outcome(2)?;
    let mut mass = BTreeMap::new();
    for cell in &out.cells {
        *mass
            .entry((cell.path.first_fill_step, cell.path.cancel_effect_step))
            .or_insert(0.0) += cell.branch.mass;
    }
    // Before the first event the fill and cancel intensities are 0.5 and 1.
    // A fill leaves the cancel clock running for the rest of the same bin.
    let survive = (-1.5_f64 * 0.25).exp();
    let cancel_first = (1.0 - survive) / 1.5;
    let fill_first = 0.5 * cancel_first;
    let cancel_survival = (-0.25_f64).exp();
    let fill_only = cancel_survival * -(-0.125_f64).exp_m1();
    let both = fill_first - fill_only;
    let expected = BTreeMap::from([
        ((None, None), survive * survive),
        ((None, Some(1)), cancel_first),
        ((None, Some(2)), survive * cancel_first),
        ((Some(1), Some(1)), both),
        ((Some(1), None), fill_only * cancel_survival),
        ((Some(1), Some(2)), fill_only * (1.0 - cancel_survival)),
        ((Some(2), Some(2)), survive * both),
        ((Some(2), None), survive * fill_only),
    ]);
    assert_eq!(mass.len(), expected.len());
    for (path, probability) in expected {
        assert_mass(mass[&path], probability);
    }
    assert_mass(out.fill_probability, fill_first * (1.0 + survive));
    assert_eq!(out.conditional_markout_ticks, Some(-2.0));
    Ok(())
}

#[test]
fn effective_cancel_has_zero_fill_and_undefined_markout() -> Result<()> {
    let mut f = Fixture::new(true, 8)?;
    let mut branch = f.root.branches.iter().next().unwrap().clone();
    branch.activate_command(&f.law, 0)?;
    f.root = f.root.with_branches(vec![branch]);
    let out = f.outcome(1)?;
    assert_eq!(out.fill_probability, 0.0);
    assert_eq!(out.conditional_markout_ticks, None);
    assert_eq!(out.cells.len(), 1);
    assert_eq!(out.cells[0].path, OrderPath::default());
    assert_eq!(out.cells[0].branch.mass, 1.0);
    Ok(())
}

#[test]
fn distinct_path_labels_share_one_branch_budget() -> Result<()> {
    let f = Fixture::new(false, 1)?;
    assert_eq!(f.outcome(1).unwrap_err(), qvi::COMPUTE_DEADLINE);
    Ok(())
}

#[test]
fn insufficient_mesh_budget_rejects_the_whole_horizon() -> Result<()> {
    let mut f = Fixture::new(false, 8)?;
    f.propagation.maximum_steps = 1;
    assert_eq!(f.outcome(1)?.step_end_times, [2.25]);
    assert!(f.outcome(2).unwrap_err().starts_with(qvi::COMPUTE_DEADLINE));
    Ok(())
}

#[test]
fn keep_rejects_an_unbound_generation_at_the_same_price() -> Result<()> {
    let f = Fixture::new(false, 8)?;
    let stale = JointOrderBinding {
        key: JointOrderIdentity::Canonical(OrderKey {
            id: 7,
            generation: 2,
        }),
        ..f.order.clone()
    };
    assert!(
        f.kernel()
            .order_outcome(&f.root, &stale, "keep", STEP_NS, TICK)
            .is_err()
    );
    Ok(())
}

#[test]
fn bundle_fifo_sweep_preserves_joint_paths_and_conditional_price_changes() -> Result<()> {
    let (mut model, mut law) = Fixture::release(false, 8);
    // Both bids rest at 100 ticks with one lot each. Q=1 takes the front bid,
    // Q>=2 takes both. Each size interval has half the channel intensity.
    let resting = (
        1,
        SideState::Order {
            total_lots: 1,
            filled_lots: 0,
            pending: OrderPending::Resting,
            reduce_only: false,
        },
    );
    let mut empty = law.catalog[1].clone();
    empty.name = "both-filled".into();
    empty.signature = empty.name.clone();
    empty.inventory_lots = 2;
    empty.sides.clear();
    law.catalog[0].sides = vec![resting; 2];
    law.catalog[1].sides = vec![resting];
    law.catalog.push(empty);
    law.order_price_fields[0].push(field(100.0));
    law.order_price_fields.push(vec![]);
    law.command_price_fields.push(vec![]);

    let one = &mut law.events[0];
    one.priority_guard = vec![0, 1];
    one.destination_slots = vec![Some(1)]; // back bid survives
    let mut both = one.clone();
    both.label = "sell-two-or-more".into();
    both.sweep = Some(SweepQuantity {
        channel: 0,
        side: -1,
        lower: 2,
        upper: None,
    });
    both.fill_legs.push(NotificationLeg {
        slot: 1,
        ..one.fill_legs[0].clone()
    });
    both.destination_slots.clear();
    law.events.push_back(both);

    model.modes.push(model.modes[1].clone());
    let marks = &mut model.modes[0].flows[0].observations;
    let mut large = marks[0].clone();
    large.label = "sell-two-or-more".into();
    large.reset.mode = 2;
    // For Q>=2 the Hawkes memory increment Q/(Q+1) lies in [2/3,1].
    large.reset.shift = vec![-9.0, 5.0 / 6.0];
    law.maximum_sweep_jump_error = 0.17;
    large.wealth = vec![vec![field(-12.0)]].into(); // two lots marked at 94 vs 100
    marks.push(large);
    model.validate()?;
    let bid = |id| JointOrderBinding {
        key: JointOrderIdentity::Canonical(OrderKey { id, generation: 1 }),
        side: 1,
        price_atoms: Some(LIMIT),
    };
    let front = bid(17);
    let back = bid(18);
    let root = model.joint_prior(
        &law,
        State {
            mode: 0,
            coordinates: vec![103.0, 0.0],
        },
        ThetaMeasure::new(vec![1.0])?,
        None,
        2.0,
        JointExecutionInitial {
            order_keys: vec![Some(front.clone()), Some(back.clone())],
            order_priority: vec![Some(0), Some(1)],
            next_priority: 2,
            commands: vec![],
            command_effects: vec![],
        },
    )?;
    let f = Fixture {
        model,
        law,
        order: front.clone(),
        root,
        mark: JointMarkWealth {
            mark_axis: 0,
            tick_lot_value: 1.0,
        },
        propagation: Propagation {
            maximum_step: 0.25,
            maximum_steps: 1,
            tolerance: 1e-9,
        },
    };
    // Request back first so prediction ordering is independent of queue position.
    let orders = [back, front];
    let out = f
        .kernel()
        .bundle_outcome(&f.root, &orders, "keep", STEP_NS, TICK)?;
    assert_eq!(out.orders, orders);
    let [back_prediction, front_prediction] = out.predictions.as_slice() else {
        panic!("expected one prediction per bid")
    };
    let fill = -(-0.25_f64).exp_m1();
    assert_mass(front_prediction.fill_probability, fill);
    assert_mass(back_prediction.fill_probability, fill / 2.0);
    for (prediction, change, markout) in [(front_prediction, -7.0, -4.0), (back_prediction, -9.0, -6.0)] {
        assert_eq!(prediction.conditional_price_change_ticks, Some(change));
        assert_eq!(prediction.conditional_markout_ticks, Some(markout));
    }

    let mut joint = BTreeMap::new();
    for cell in &out.cells {
        let [back_path, front_path] = cell.paths.as_slice() else {
            panic!("expected both bid paths in every cell")
        };
        let quantities = (back_path.filled_atoms, front_path.filled_atoms);
        let outcome = (
            cell.branch.mass,
            cell.inventory_lots,
            cell.branch.state.coordinates[0],
            cell.branch.accrued_wealth,
        );
        assert!(joint.insert(quantities, outcome).is_none());
        for path in [back_path, front_path] {
            assert_eq!(path.first_fill_step, (path.filled_atoms > 0).then_some(1));
            assert_eq!(
                path.fill_price_times_quantity_atoms,
                i128::from(path.filled_atoms * LIMIT)
            );
        }
    }
    assert_eq!(joint.len(), 3);
    for (lots, probability, inventory, price, wealth) in [
        ((0, 0), 1.0 - fill, 0, 103.0, 0.0),
        ((0, LOT), fill / 2.0, 1, 98.0, -2.0),
        ((LOT, LOT), fill / 2.0, 2, 94.0, -12.0),
    ] {
        let (mass, lots_held, mark, cash) = joint[&lots];
        assert_mass(mass, probability);
        assert_eq!((lots_held, mark, cash), (inventory, price, wealth));
    }
    Ok(())
}
