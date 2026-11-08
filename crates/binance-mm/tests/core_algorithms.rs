use binance_mm::joint::{
    Budget,
    control::{self, Action, Command, Constraints, MarginTier, Money, Plan, Simulation},
    hawkes::{Channel, EventKind, Mark, MarkBin, MarkLaw, Parameters},
    inference::{Belief, DepthEvidence, HiddenModel, Observation},
    latency::{Clock, Hazard, LatencyModel},
    market::{Cancellation, Level, Market, OrderKey, Owner, Segment},
    mpc::{self, Continuation, Dependencies, Domain, Request, Slot},
    numeric::Random,
};
use std::{collections::BTreeMap, time::Duration};
fn budget() -> Budget {
    Budget {
        events: 10000,
        states: 2000,
        iterations: 1000,
        tolerance: 1e-8,
    }
}
fn law() -> MarkLaw {
    MarkLaw {
        bins: vec![MarkBin {
            lower: 1,
            upper: 9,
            offset: 0,
            probability: 0.99,
        }],
        tail_start: 10,
        tail_probability: 0.01,
        tail_success: 0.5,
        tail_offset: 0,
    }
}
fn parameters(kind: EventKind, rate: f64) -> Parameters {
    Parameters {
        beta: vec![2.0],
        excitation: vec![vec![vec![0.2]]],
        channels: vec![Channel {
            price_step: 1.0,
            kind,
            cap: 2.0 * rate,
            weights: vec![0.0; 8],
            mark_scale: 10.0,
            marks: law(),
        }],
    }
}
fn hazard(rate: f64) -> Hazard {
    Hazard {
        knots: vec![0.0],
        log_rates: vec![rate.ln()],
        coefficients: vec![],
    }
}
fn model(rate: f64) -> HiddenModel {
    HiddenModel {
        parameters: vec![parameters(EventKind::AddBid, rate)],
        prior: vec![1.0],
        transition: vec![vec![1.0]],
        change_rates: vec![0.1],
        state_rates: vec![0.0],
        cancellations: vec![Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        }],
        deliveries: vec![hazard(1.0)],
    }
}
fn market() -> Market {
    let level = || Level {
        segments: vec![Segment {
            owner: Owner::External { born: 0.0 },
            quantity: 1000,
        }],
    };
    Market {
        time: 0.0,
        bids: BTreeMap::from([(98, level()), (99, level())]),
        asks: BTreeMap::from([(101, level()), (102, level())]),
        bid_floor: 98,
        ask_ceiling: 102,
        reference: 100.0,
        mark_price: 100.0,
        fills: vec![],
        trades: BTreeMap::new(),
    }
}
fn simulation() -> Simulation {
    Simulation {
        horizon: 0.1,
        continuation_end: 0.2,
        resolution_end: 10.0,
        initial_inventory: 0,
        initial_cash: 10000.0,
        initial_delivered: control::observed(&market(), 0, 10000.0).unwrap(),
        money: Money {
            tick_lot_value: 1.0,
            maker_fee: 0.001,
            taker_fee: 0.002,
            operating_cost_per_second: 0.0,
        },
        constraints: Constraints {
            max_absolute_inventory: 100,
            max_live_orders: 10,
            protected_wealth: 10000.0,
            tail_alpha: 0.9,
            remaining_tail_budget: 100.0,
            isolated_equity: 1000.0,
            initial_margin_rate: 0.01,
            margin_tiers: vec![MarginTier {
                floor: 0.0,
                cap: 1e9,
                rate: 0.005,
                cumulative: 0.0,
            }],
            maximum_requests: 100,
        },
        latency: vec![LatencyModel {
            clocks: [
                Clock::SendEffective,
                Clock::SendAck,
                Clock::MatchPrivate,
                Clock::MarketPublic,
                Clock::SocketQueue,
                Clock::DurableIntent,
            ]
            .into_iter()
            .map(|c| (c, hazard(1000.0)))
            .collect(),
        }],
        latency_features: vec![vec![]],
        funding: vec![],
        average_reward_rate: None,
        support: None,
    }
}

fn request() -> Request {
    Request {
        dependencies: Dependencies {
            book: 1,
            private: 1,
            account: 1,
            rules: 1,
            model: 1,
            mandate: 1,
        },
        expires_at: 1.0,
        domain: Domain {
            reduction: None,
            rules: binance_protocol::rules::LimitRules {
                symbol: "SYNTHETIC".into(),
                version: 1,
                units: binance_protocol::Units {
                    price_decimals: 0,
                    quantity_decimals: 0,
                    tick: 1,
                    lot: 1,
                },
                min_price: 1,
                max_price: 1000,
                min_quantity: 1,
                max_quantity: 10,
                min_notional_product_atoms: 1,
            },
            command_id_start: 1,
            slots: vec![Slot {
                side: 1,
                existing: None,
                replacement_id: 10,
                minimum_price_tick: 99,
                maximum_price_tick: 99,
                maximum_lots: 2,
            }],
        },
        warm: vec![0, 99, 0],
        simulation: simulation(),
        continuation: Continuation { stages: vec![] },
        search_seeds: vec![1, 2],
        holdout_seeds: vec![3, 4],
        maximum_evaluations: 10,
        deadline_millis: 10000,
        standard_error_multiple: 2.0,
    }
}

#[test]
fn nested_computation_budgets_cannot_be_reset_by_a_worker() {
    use binance_mm::joint::compute::{self, Work};
    let parent = Work::new(None, 3).unwrap();
    let child = Work::new(None, 100).unwrap();
    let error = parent
        .run(|| {
            compute::checkpoint()?;
            child.run(|| {
                compute::checkpoint()?;
                compute::checkpoint()?;
                compute::checkpoint()
            })
        })
        .unwrap_err();
    assert_eq!(error, compute::OPERATIONS);
    assert_eq!(parent.remaining(), 0);
    compute::checkpoint().unwrap();
    let cancelled = Work::new(None, 100).unwrap();
    cancelled.cancel();
    assert_eq!(
        cancelled.run(compute::checkpoint).unwrap_err(),
        compute::CANCELLED
    );
    let expired = Work::new(Some(Duration::ZERO), 100).unwrap();
    assert_eq!(
        expired.run(compute::checkpoint).unwrap_err(),
        compute::DEADLINE
    );
}

#[test]
fn interrupted_mpc_never_returns_a_partially_evaluated_action() {
    use binance_mm::joint::compute::{self, Work};
    let m = model(1e-12);
    let belief = Belief::new(&m, market(), &budget()).unwrap();
    let r = request();
    let measurement = Work::new(None, 10_000_000).unwrap();
    measurement
        .run(|| mpc::solve(&m, &belief, &r, &budget()))
        .unwrap();
    let used = 10_000_000 - measurement.remaining();
    let mut bounded_incumbent = false;
    for limit in (1..used).step_by((used / 40).max(1) as usize) {
        let work = Work::new(None, limit).unwrap();
        match work.run(|| mpc::solve(&m, &belief, &r, &budget())) {
            Ok(p) => {
                if p.stop_reason.is_some() {
                    assert!(p.retained_incumbent);
                    assert_eq!(p.selected_point, r.warm);
                    assert_eq!(p.holdout.samples, 2);
                    bounded_incumbent = true;
                    break;
                }
            }
            Err(e) => assert!(compute::is_stop(&e), "{e}"),
        }
    }
    assert!(bounded_incumbent);
}

#[test]
fn protocol_prefixes_distinguish_serial_overlap_and_native_amend() {
    use binance_mm::joint::reachability::{self, enumerate};
    let mut m = market();
    let old = OrderKey {
        id: 1,
        generation: 0,
    };
    m.post(old.clone(), 1, 99, 2).unwrap();
    let cancel = Command {
        id: 1,
        after_ack: vec![],
        action: Action::Cancel { key: old.clone() },
    };
    let post = Command {
        id: 2,
        after_ack: vec![1],
        action: Action::Post {
            key: OrderKey {
                id: 2,
                generation: 0,
            },
            side: 1,
            price: 99,
            lots: 2,
        },
    };
    let serial = Plan {
        commands: vec![cancel.clone(), post.clone()],
    };
    let limits = Budget {
        states: 10000,
        ..budget()
    };
    let s = enumerate(
        reachability::initial(&m, 0, &serial).unwrap(),
        &serial,
        &limits,
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(s.maximum_live_orders, 1);
    assert_eq!(s.upper_inventory, 4);
    let overlap = Plan {
        commands: vec![
            cancel,
            Command {
                after_ack: vec![],
                ..post
            },
        ],
    };
    let o = enumerate(
        reachability::initial(&m, 0, &overlap).unwrap(),
        &overlap,
        &limits,
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(o.maximum_live_orders, 2);
    assert_eq!(o.upper_inventory, 4);
    let amend = Plan {
        commands: vec![Command {
            id: 3,
            after_ack: vec![],
            action: Action::Amend {
                key: old,
                new_generation: 1,
                price: 99,
                total_lots: 3,
            },
        }],
    };
    let a = enumerate(
        reachability::initial(&m, 0, &amend).unwrap(),
        &amend,
        &limits,
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(a.maximum_live_orders, 1);
    assert_eq!(a.upper_inventory, 3);
    assert!(
        enumerate(
            reachability::initial(&m, 0, &serial).unwrap(),
            &serial,
            &Budget {
                states: 1,
                ..budget()
            },
            |_| Ok(())
        )
        .is_err()
    );
    assert!(
        enumerate(
            reachability::initial(&m, 0, &serial).unwrap(),
            &serial,
            &limits,
            |s| if s.inventory > 1 {
                Err("intermediate inventory unsafe".into())
            } else {
                Ok(())
            }
        )
        .is_err()
    );
}

fn finite_kernel(informative: bool) -> binance_mm::joint::pomdp::Kernel {
    use binance_mm::joint::pomdp::{Edge, Kernel, State};
    let state = || State {
        parameter_group: 0,
        terminal_increment: 0.0,
        exit_loss: 0.0,
    };
    let action = |wins: usize| {
        (0..2)
            .map(|i| {
                vec![Edge {
                    next: i,
                    observation: 0,
                    probability: 1.0,
                    wealth_delta: if i == wins { 1.0 } else { -1.0 },
                    duration: 1.0,
                    path_loss: 0.0,
                }]
            })
            .collect()
    };
    let mut actions = vec![action(0), action(1)];
    if informative {
        actions.push(
            (0..2)
                .map(|i| {
                    vec![Edge {
                        next: i,
                        observation: i as u64 + 1,
                        probability: 1.0,
                        wealth_delta: -0.1,
                        duration: 1.0,
                        path_loss: 0.0,
                    }]
                })
                .collect(),
        );
    }
    Kernel {
        states: vec![state(), state()],
        actions,
        average_reward_rate: 0.0,
    }
}

#[test]
fn pomdp_continuation_uses_information_instead_of_hidden_truth() {
    use binance_mm::joint::pomdp;
    let hidden = finite_kernel(false);
    let solved = pomdp::solve(&hidden, &[0.5, 0.5], 2, 0.9, 1.0, &budget()).unwrap();
    assert_eq!(solved.value, 0.0);
    let informed = finite_kernel(true);
    let solved = pomdp::solve(&informed, &[0.5, 0.5], 2, 0.9, 1.0, &budget()).unwrap();
    assert!((solved.value - 0.9).abs() < 1e-12);
    assert_eq!(solved.policy.action, Some(2));
    assert_eq!(solved.policy.delivered(1, 1.0).unwrap().action, Some(0));
    assert_eq!(solved.policy.delivered(2, 1.0).unwrap().action, Some(1));
    assert!((solved.losses.iter().map(|a| a.probability).sum::<f64>() - 1.0).abs() < 1e-12);
    assert!(
        pomdp::solve(
            &informed,
            &[0.5, 0.5],
            3,
            0.9,
            1.0,
            &Budget {
                iterations: 1,
                ..budget()
            }
        )
        .is_err()
    );
}

#[test]
fn pomdp_tail_law_keeps_rare_losses_and_robust_parameter_groups() {
    use binance_mm::joint::pomdp::{self, Edge, Kernel, State};
    let states = vec![
        State {
            parameter_group: 0,
            terminal_increment: 0.0,
            exit_loss: 0.0,
        },
        State {
            parameter_group: 1,
            terminal_increment: 0.0,
            exit_loss: 0.0,
        },
    ];
    let risky = (0..2)
        .map(|i| {
            vec![Edge {
                next: i,
                observation: 0,
                probability: 1.0,
                wealth_delta: 1.0,
                duration: 1.0,
                path_loss: if i == 1 { 100.0 } else { 0.0 },
            }]
        })
        .collect();
    let safe = (0..2)
        .map(|i| {
            vec![Edge {
                next: i,
                observation: 0,
                probability: 1.0,
                wealth_delta: 0.1,
                duration: 1.0,
                path_loss: 0.0,
            }]
        })
        .collect();
    let k = Kernel {
        states,
        actions: vec![risky, safe],
        average_reward_rate: 0.0,
    };
    let solution = pomdp::solve(&k, &[0.999, 0.001], 1, 0.9, 10.0, &budget()).unwrap();
    assert_eq!(solution.policy.action, Some(1));
    assert_eq!(solution.worst_parameter_es, 0.0);
}

#[test]
fn joint_queue_prior_preserves_rank_correlation_and_publication_uncertainty() {
    use binance_mm::joint::queue_filter::{self, Placement, Prior, Published};
    let mut external = market();
    external.bids.get_mut(&99).unwrap().segments[0].quantity = 2;
    let a = OrderKey {
        id: 1,
        generation: 0,
    };
    let b = OrderKey {
        id: 2,
        generation: 0,
    };
    let place = |key: OrderKey, rank| Placement {
        key,
        side: 1,
        price: 99,
        remaining: 2,
        external_ahead: rank,
        priority: 0,
    };
    let priors = vec![
        Prior {
            parameter: 0,
            log_weight: 0.5_f64.ln(),
            external: external.clone(),
            placements: vec![place(a.clone(), 0), place(b.clone(), 2)],
            publication: vec![Published {
                side: 1,
                price: 99,
                quantity: 4,
                included_own: vec![a.clone()],
            }],
        },
        Prior {
            parameter: 0,
            log_weight: 0.5_f64.ln(),
            external,
            placements: vec![place(b.clone(), 0), place(a.clone(), 2)],
            publication: vec![Published {
                side: 1,
                price: 99,
                quantity: 4,
                included_own: vec![a.clone()],
            }],
        },
    ];
    let mdl = model(1e-12);
    let belief = queue_filter::initialize(&mdl, &priors, &budget()).unwrap();
    assert_eq!(belief.hypotheses.len(), 2);
    let mut outcomes = Vec::new();
    for h in &belief.hypotheses {
        let next = h
            .market
            .event_branches(
                EventKind::ConsumeBid,
                &Mark {
                    quantity: 3,
                    offset: 0,
                },
                &mdl.cancellations[0],
                &budget(),
            )
            .unwrap()
            .remove(0)
            .0;
        let fa = 2 - next.remaining(&a);
        let fb = 2 - next.remaining(&b);
        assert_eq!(fa + fb, 2);
        outcomes.push((fa, fb));
    }
    assert!(outcomes.contains(&(2, 0)));
    assert!(outcomes.contains(&(0, 2)));
    assert!(!outcomes.contains(&(2, 2)));
    let mut bad = priors[0].clone();
    bad.publication[0].quantity = 3;
    assert!(bad.materialize().is_err());
}

#[test]
fn adaptive_bridge_requires_independent_adequate_confirmation() {
    use binance_mm::joint::queue_filter::AdaptiveFilter;
    let m = model(1e-12);
    let mut b = Belief::new(&m, market(), &budget()).unwrap();
    let o = Observation {
        reference: None,
        mark_price: None,
        local_sequence: 1,
        received_at: 0.1,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![DepthEvidence {
            side: 1,
            price: 99,
            lower: 1000,
            upper: 1000,
        }],
        trades: vec![],
        private: vec![],
        source: "public".into(),
        latency_features: vec![],
    };
    let f = AdaptiveFilter {
        initial_paths: 1,
        maximum_paths: 8,
        growth_factor: 2,
        minimum_effective_samples: 4.0,
        minimum_effective_fraction: 0.5,
        pilot_seed: 1,
        confirmation_seed: 2,
    };
    let result = f.update(&mut b, &m, &o, &budget()).unwrap();
    assert!(result.accepted);
    assert_eq!(
        result.attempts.iter().map(|a| a.paths).collect::<Vec<_>>(),
        vec![1, 2, 4]
    );
    assert_eq!(b.available_at, 0.1);
    let mut b = Belief::new(&m, market(), &budget()).unwrap();
    let before = serde_json::to_vec(&b).unwrap();
    let f = AdaptiveFilter {
        minimum_effective_samples: 100.0,
        ..f
    };
    assert!(!f.update(&mut b, &m, &o, &budget()).unwrap().accepted);
    assert_eq!(before, serde_json::to_vec(&b).unwrap());
}

#[test]
fn corrupted_external_belief_is_rejected_atomically() {
    let m = model(1e-12);
    let original = Belief::new(&m, market(), &budget()).unwrap();
    let o = Observation {
        reference: None,
        mark_price: None,
        local_sequence: 1,
        received_at: 0.1,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![],
        trades: vec![],
        private: vec![],
        source: "public".into(),
        latency_features: vec![],
    };
    for corruption in 0..3 {
        let mut b = original.clone();
        match corruption {
            0 => b.hypotheses[0].memory.h.clear(),
            1 => b.hypotheses[0].parameter = 100,
            _ => b.hypotheses[0].memory.h[0][0] = 10.0,
        };
        let before = serde_json::to_vec(&b).unwrap();
        assert!(b.update(&m, &o, 4, &mut Random::new(1), &budget()).is_err());
        assert_eq!(before, serde_json::to_vec(&b).unwrap());
    }
}

#[test]
fn adaptive_horizon_keeps_one_terminal_boundary_and_common_seeds() {
    use binance_mm::joint::adaptive::{self, Settings};
    let m = model(1e-12);
    let b = Belief::new(&m, market(), &budget()).unwrap();
    let r = request();
    let settings = Settings {
        maximum_horizon: 0.18,
        growth_factor: 1.5,
        absolute_value_tolerance: 1e-10,
        standard_error_multiple: 2.0,
        required_stable_extensions: 1,
        critical_times: vec![0.12],
    };
    let result = adaptive::solve(&m, &b, &r, &settings, &budget()).unwrap();
    assert!(result.empirically_stable);
    assert_eq!(result.trace.len(), 2);
    assert_eq!(result.trace[1].horizon, 0.12);
    assert_eq!(
        result.proposal.continuation_end,
        r.simulation.continuation_end
    );
    let quantile = hazard(2.0).quantile(0.5, 0.5, &[]).unwrap();
    assert!((quantile - (0.5 + 0.5 * 2.0_f64.ln())).abs() < 1e-12);
}

#[test]
fn delayed_acks_cannot_reopen_cancelled_or_superseded_generations() {
    use binance_mm::joint::control::OrderView;
    let mut delivered = control::observed(&market(), 0, 10000.0).unwrap();
    delivered.time = 3.0;
    delivered
        .merge_ack(
            2,
            true,
            Some(OrderView {
                id: 9,
                generation: 1,
                source_time: 2.0,
                total: 1,
                terminal: true,
            }),
        )
        .unwrap();
    delivered
        .merge_ack(
            1,
            true,
            Some(OrderView {
                id: 9,
                generation: 0,
                source_time: 1.0,
                total: 5,
                terminal: false,
            }),
        )
        .unwrap();
    assert_eq!(delivered.remaining[&9], 0);
    delivered.merge_private(1, 1, -99.0, 9).unwrap();
    assert_eq!(delivered.inventory, 1);
    assert_eq!(delivered.remaining[&9], 0);
    let before = serde_json::to_vec(&delivered).unwrap();
    assert!(delivered.merge_ack(2, false, None).is_err());
    assert_eq!(before, serde_json::to_vec(&delivered).unwrap());
    delivered
        .merge_ack(
            3,
            true,
            Some(OrderView {
                id: 10,
                generation: 0,
                source_time: 2.5,
                total: 4,
                terminal: false,
            }),
        )
        .unwrap();
    delivered.merge_private(1, 2, -198.0, 10).unwrap();
    assert_eq!(delivered.remaining[&10], 2);
}

#[test]
fn a_cancel_sent_before_native_amend_still_targets_venue_identity() {
    let mut m = market();
    let key = OrderKey {
        id: 9,
        generation: 1,
    };
    m.post(key, 1, 99, 2).unwrap();
    assert_eq!(m.cancel_identity(9).unwrap(), 2);
    assert_eq!(m.bids[&99].external().unwrap(), 1000);
    use binance_mm::joint::reachability;
    let mut m = market();
    m.post(
        OrderKey {
            id: 9,
            generation: 1,
        },
        1,
        99,
        2,
    )
    .unwrap();
    let plan = Plan {
        commands: vec![Command {
            id: 1,
            after_ack: vec![],
            action: Action::Cancel {
                key: OrderKey {
                    id: 9,
                    generation: 0,
                },
            },
        }],
    };
    let mut cancelled = false;
    reachability::enumerate(
        reachability::initial(&m, 0, &plan).unwrap(),
        &plan,
        &budget(),
        |s| {
            if s.commands[0] == reachability::Status::SuccessAwaitAck {
                assert!(s.live.iter().all(|o| o.key.id != 9));
                cancelled = true;
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(cancelled);
}

#[test]
fn action_domain_contains_market_and_ioc_reduce_without_amount_buckets() {
    let mut r = request();
    r.domain.slots.clear();
    r.domain.reduction = Some(mpc::Reduction {
        side: -1,
        minimum_price_tick: 98,
        maximum_price_tick: 99,
        maximum_lots: 3,
    });
    let market = r.domain.compile(&[1, 98, 2]).unwrap().unwrap();
    assert!(matches!(
        market.commands[0].action,
        Action::Reduce {
            side: -1,
            lots: 2,
            limit: None
        }
    ));
    let ioc = r.domain.compile(&[2, 99, 3]).unwrap().unwrap();
    assert!(matches!(
        ioc.commands[0].action,
        Action::Reduce {
            side: -1,
            lots: 3,
            limit: Some(99)
        }
    ));
    assert!(r.domain.compile(&[1, 99, 0]).unwrap().is_none());
}

fn core_cycle() -> binance_mm::joint::core::Cycle {
    use binance_mm::joint::{
        adaptive::Settings,
        artifact::{Artifact, Evidence, Support},
        queue_filter::{AdaptiveFilter, Prior},
    };
    let model = model(1e-12);
    let artifact = Artifact {
        schema: 1,
        symbol: "SYNTHETIC".into(),
        version: 1,
        observation_semantics: "synthetic joint available observations".into(),
        features: binance_mm::joint::market::FEATURE_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        model,
        support: Support {
            minimum_spread_ticks: 1,
            maximum_spread_ticks: 10,
            maximum_order_lots: 10,
            maximum_inventory_lots: 100,
            minimum_reference: 1.0,
            maximum_reference: 1000.0,
        },
        budget: budget(),
        evidence: Evidence {
            dataset_sha256: "b".repeat(64),
            rules_version: 1,
            reference_version: "synthetic".into(),
            training_cutoff: -3.0,
            validation_start: -2.0,
            validation_end: -1.0,
            joint_log_score: 0.0,
            tail_coverage_error: 0.0,
            action_sensitivity: 0.0,
            measured_compute_seconds: 0.01,
            own_execution_samples: 0,
            provenance: "synthetic algorithm integration test; no account evidence".into(),
        },
        content_sha256: String::new(),
    }
    .seal()
    .unwrap();
    binance_mm::joint::core::Cycle {
        artifact,
        resume: None,
        queue_prior: vec![Prior {
            parameter: 0,
            log_weight: 0.0,
            external: market(),
            placements: vec![],
            publication: vec![],
        }],
        observations: vec![],
        filter: AdaptiveFilter {
            initial_paths: 4,
            maximum_paths: 8,
            growth_factor: 2,
            minimum_effective_samples: 4.0,
            minimum_effective_fraction: 0.5,
            pilot_seed: 1,
            confirmation_seed: 2,
        },
        control: request(),
        horizon: Settings {
            maximum_horizon: 0.18,
            growth_factor: 1.5,
            absolute_value_tolerance: 1e-10,
            standard_error_multiple: 2.0,
            required_stable_extensions: 1,
            critical_times: vec![],
        },
        maximum_operations: 10_000_000,
    }
}

#[test]
fn complete_core_cycle_is_executable_as_a_versioned_cli_job() {
    let job = binance_mm::joint::job::Job::Core(Box::new(core_cycle()));
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("core.json");
    let output = dir.path().join("output.json");
    std::fs::write(&input, serde_json::to_vec(&job).unwrap()).unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_joint-model"))
        .args([
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--maximum-input-bytes",
            "1000000",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(value["model_proposal_available"], true);
    assert_eq!(value["proposal"]["proposal"]["dependencies"]["model"], 1);
}

#[test]
fn core_cycle_blocks_future_artifacts_and_inadequate_observations() {
    let mut c = core_cycle();
    c.artifact.evidence.validation_end = 1.0;
    c.artifact.evidence.validation_start = 0.5;
    c.artifact = c.artifact.seal().unwrap();
    assert!(c.run().unwrap_err().contains("unavailable"));
    let mut c = core_cycle();
    c.filter.minimum_effective_samples = 100.0;
    c.observations.push(Observation {
        reference: None,
        mark_price: None,
        local_sequence: 1,
        received_at: 0.05,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![],
        trades: vec![],
        private: vec![],
        source: "public".into(),
        latency_features: vec![],
    });
    let result = c.run().unwrap();
    assert!(!result.model_proposal_available);
    assert!(result.proposal.is_none());
    assert_eq!(result.belief.available_at, 0.0);
}

#[test]
fn passive_price_offsets_and_positive_price_jumps_share_physical_support() {
    use binance_mm::joint::hawkes::{ExactEvent, Memory, exact_nll_with_context};
    let mut p = parameters(EventKind::AddBid, 2.0);
    p.channels[0].marks = MarkLaw {
        bins: vec![
            MarkBin {
                lower: 1,
                upper: 1,
                offset: 0,
                probability: 0.5,
            },
            MarkBin {
                lower: 1,
                upper: 1,
                offset: 2,
                probability: 0.5,
            },
        ],
        tail_start: 2,
        tail_probability: 0.0,
        tail_success: 0.5,
        tail_offset: 0,
    };
    let m = market();
    let context = m.mark_context(&p).unwrap();
    assert_eq!(
        context
            .log_probability(
                &p,
                0,
                &Mark {
                    quantity: 1,
                    offset: 0
                }
            )
            .unwrap(),
        0.0
    );
    assert_eq!(
        context
            .log_probability(
                &p,
                0,
                &Mark {
                    quantity: 1,
                    offset: 2
                }
            )
            .unwrap(),
        f64::NEG_INFINITY
    );
    let mut rng = Random::new(14);
    for _ in 0..100 {
        assert_eq!(context.sample(&p, 0, &mut rng).unwrap().offset, 0);
    }
    let mut p = parameters(EventKind::ReferenceDown, 2.0);
    p.excitation[0][0][0] = 0.0;
    let mut m = market();
    m.reference = 2.5;
    let context = m.mark_context(&p).unwrap();
    assert!(
        (context
            .log_probability(
                &p,
                0,
                &Mark {
                    quantity: 1,
                    offset: 0
                }
            )
            .unwrap()
            .exp()
            - 0.5)
            .abs()
            < 1e-12
    );
    let event = ExactEvent {
        time: 0.2,
        channel: 0,
        mark: Mark {
            quantity: 1,
            offset: 0,
        },
        features_after: m.features().unwrap(),
        mark_context_after: Some(context.clone()),
    };
    let nll = exact_nll_with_context(
        &p,
        &m.features().unwrap(),
        0.0,
        0.5,
        &[event],
        Some(&context),
    )
    .unwrap();
    assert!((nll - 1.0).abs() < 1e-12);
    m.reference = 1.0;
    let mut memory = Memory::empty(&p, 0.0).unwrap();
    assert!(
        binance_mm::joint::market::next_event(&p, &mut memory, &m, 1.0, &mut rng, &budget())
            .unwrap()
            .is_none()
    );
}

#[test]
fn long_finite_policy_uses_a_flat_arena_and_iterative_belief_dag() {
    use binance_mm::joint::pomdp::{self, Edge, Kernel, State};
    let kernel = Kernel {
        states: vec![State {
            parameter_group: 0,
            terminal_increment: -5.0,
            exit_loss: 0.0,
        }],
        actions: vec![vec![vec![Edge {
            next: 0,
            observation: 0,
            probability: 1.0,
            wealth_delta: 0.01,
            duration: 1.0,
            path_loss: 0.0,
        }]]],
        average_reward_rate: 0.0,
    };
    let solution = pomdp::solve(&kernel, &[1.0], 256, 0.9, 1.0, &budget()).unwrap();
    assert!((solution.value - (-5.0 + 2.56)).abs() < 1e-10);
    assert_eq!(solution.policy.nodes.len(), 257);
    let encoded = serde_json::to_vec(&solution).unwrap();
    let decoded: binance_mm::joint::pomdp::Solution = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.policy.nodes.len(), 257);
}

#[test]
fn feature_schema_mismatch_and_duplicate_seed_precision_are_rejected() {
    let mut cycle = core_cycle();
    cycle.artifact.features.swap(1, 2);
    assert!(cycle.artifact.seal().is_err());
    let m = model(1e-12);
    let b = Belief::new(&m, market(), &budget()).unwrap();
    let mut r = request();
    r.search_seeds = vec![1, 1];
    assert!(mpc::solve(&m, &b, &r, &budget()).is_err());
}

#[test]
fn cycle_resume_preserves_posterior_history_and_checks_artifact_identity() {
    use binance_mm::joint::core::Resume;
    let mut first = core_cycle();
    first.observations.push(Observation {
        reference: None,
        mark_price: None,
        local_sequence: 1,
        received_at: 0.05,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![],
        trades: vec![],
        private: vec![],
        source: "public".into(),
        latency_features: vec![],
    });
    let output = first.run().unwrap();
    assert_eq!(output.belief.local_sequence, 1);
    let mut second = core_cycle();
    second.queue_prior.clear();
    second.resume = Some(Resume {
        artifact_hash: output.artifact_hash.clone(),
        belief: Box::new(output.belief.clone()),
    });
    let result = second.run().unwrap();
    assert_eq!(result.belief.local_sequence, 1);
    assert_eq!(result.belief.hypotheses[0].origin, 0.0);
    assert_eq!(result.belief.available_at, 0.05);
    let mut bad = core_cycle();
    bad.queue_prior.clear();
    bad.resume = Some(Resume {
        artifact_hash: "different".into(),
        belief: Box::new(output.belief),
    });
    assert!(bad.run().is_err());
}

#[test]
fn reference_and_mark_observations_update_the_joint_posterior_at_source_time() {
    use binance_mm::joint::inference::PriceEvidence;
    let m = model(1e-12);
    let mut low = market();
    low.reference = 99.0;
    let mut high = market();
    high.reference = 101.0;
    let mut b =
        Belief::from_joint_prior(&m, vec![(0, low, 0.5), (0, high, 0.5)], &budget()).unwrap();
    let o = Observation {
        local_sequence: 1,
        received_at: 0.1,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![],
        trades: vec![],
        private: vec![],
        source: "reference".into(),
        latency_features: vec![],
        reference: Some(PriceEvidence {
            lower: 100.999,
            upper: 101.001,
        }),
        mark_price: Some(PriceEvidence {
            lower: 100.0,
            upper: 100.0,
        }),
    };
    b.update(&m, &o, 128, &mut Random::new(31), &budget())
        .unwrap();
    assert!(b.hypotheses.iter().all(|h| h.market.reference == 101.0));
    assert!((b.hypotheses.iter().map(|h| h.weight).sum::<f64>() - 1.0).abs() < 1e-12);
    assert_eq!(b.hypotheses[0].market.mid().unwrap(), 100.0);
}

#[test]
fn fractional_price_innovations_and_ctmc_use_the_declared_grid() {
    use binance_mm::joint::{
        ctmc::{FrozenEvent, compile_model_events},
        hawkes::Memory,
    };
    let mut p = parameters(EventKind::ReferenceDown, 2.0);
    p.channels[0].price_step = 0.01;
    let m = market();
    let next = m
        .event_branches_with_step(
            EventKind::ReferenceDown,
            &Mark {
                quantity: 10,
                offset: 0,
            },
            0.01,
            &model(1.0).cancellations[0],
            &budget(),
        )
        .unwrap()
        .remove(0)
        .0;
    assert!((next.reference - 99.9).abs() < 1e-12);
    let events =
        compile_model_events(&m, &p, &Memory::empty(&p, 0.0).unwrap(), &[10], &budget()).unwrap();
    assert!(
        events
            .iter()
            .filter(|e| matches!(e.event, FrozenEvent::Market { .. }))
            .all(|e| matches!(e.event,FrozenEvent::Market{price_step,..}if price_step==0.01))
    );
    let mut p = parameters(EventKind::AddBid, 1.0);
    p.channels[0].price_step = 0.1;
    assert!(p.validate(1e-8, 1000).is_err());
}
