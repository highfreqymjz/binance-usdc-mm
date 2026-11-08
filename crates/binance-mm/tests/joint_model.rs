use binance_mm::joint::{
    Budget,
    artifact::{Acceptance, Artifact, Evidence, Support},
    control::{
        self, Action, Command, Constraints, Decision, Delivered, FiniteAction, Funding,
        IntegerAxis, MarginTier, Money, Plan, Simulation, Transition, ValueGrid,
    },
    hawkes::{
        Channel, EventKind, ExactEvent, Mark, MarkBin, MarkLaw, Memory, Parameters, exact_nll,
        validate_ensemble,
    },
    inference::{Belief, DepthEvidence, HiddenModel, Observation},
    latency::{Censor, Clock, Hazard, LatencyModel, Sample},
    market::{Cancellation, Level, Market, OrderKey, Owner, Segment, cancellation_splits},
    numeric::{FitOptions, Random, stability_certificate},
    training::{EventWindow, fit_exact, fit_marks, rewarm, time_rescaling},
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
    }
}
#[test]
fn spectral_certificate_accepts_stable_large_row_sum_and_rejects_switching_instability() {
    let (bound, witness) =
        stability_certificate(&[vec![0.0, 2.0], vec![0.1, 0.0]], 1e-8, 100).unwrap();
    assert!(bound < 1.0);
    assert_eq!(witness.len(), 2);
    assert!(stability_certificate(&[vec![0.0, 2.0], vec![0.6, 0.0]], 1e-8, 100).is_err());
    let channel = parameters(EventKind::AddBid, 1.0).channels[0].clone();
    let a = Parameters {
        beta: vec![1.0],
        channels: vec![channel.clone(), channel],
        excitation: vec![vec![vec![0.0], vec![2.0]], vec![vec![0.0], vec![0.0]]],
    };
    let mut b = a.clone();
    b.excitation = vec![vec![vec![0.0], vec![0.0]], vec![vec![0.6], vec![0.0]]];
    a.validate(1e-8, 100).unwrap();
    b.validate(1e-8, 100).unwrap();
    assert!(validate_ensemble(&[a, b], 1e-8, 100).is_err());
}
#[test]
fn exact_hawkes_likelihood_includes_integral_marks_and_event_prestate() {
    let p = parameters(EventKind::AddBid, 1.0);
    let features = vec![0.0; 8];
    let mark = Mark {
        quantity: 5,
        offset: 0,
    };
    let event = ExactEvent {
        mark_context_after: None,
        time: 0.5,
        channel: 0,
        mark: mark.clone(),
        features_after: features.clone(),
    };
    let nll = exact_nll(&p, &features, 0.0, 1.0, &[event]).unwrap();
    let expected = 1.0 + 0.2 * (5.0 / 15.0) * (1.0 - (-1.0_f64).exp())
        - p.channels[0].marks.log_probability(&mark);
    assert!((nll - expected).abs() < 1e-12);
    let mut memory = Memory::empty(&p, 0.0).unwrap();
    memory.advance(&p, 0.5).unwrap();
    memory.excite(&p, 0, &mark).unwrap();
    assert!((memory.rates(&p, &features).unwrap()[0] - (1.0 + 0.2 * 2.0 / 3.0)).abs() < 1e-12);
}
#[test]
fn mark_law_has_normalized_unbounded_tail_and_fit_retains_unseen_mass() {
    let l = law();
    l.validate().unwrap();
    let sum: f64 = (1..1000)
        .map(|q| {
            l.log_probability(&Mark {
                quantity: q,
                offset: 0,
            })
            .exp()
        })
        .sum();
    assert!((sum - 1.0).abs() < 1e-12);
    assert!(
        l.log_probability(&Mark {
            quantity: 10000,
            offset: 0
        })
        .is_finite()
    );
    let fit = fit_marks(&[(1, 0, 20.0), (2, 0, 10.0), (30, 0, 2.0)], 10, 0, 4, 0.5).unwrap();
    fit.validate().unwrap();
    assert!(fit.tail_probability > 0.0);
    assert!(fit.bins.len() > 1);
}
#[test]
fn latency_interval_right_censor_and_left_entry_are_exact() {
    let h = hazard(2.0);
    let sample = |censor| Sample {
        features: vec![],
        censor,
        entry: 0.5,
        weight: 1.0,
    };
    assert!((h.log_likelihood(&sample(Censor::Right(1.0))).unwrap() + 1.0).abs() < 1e-12);
    assert!(
        (h.log_likelihood(&sample(Censor::Exact(1.0))).unwrap() - (2.0_f64.ln() - 1.0)).abs()
            < 1e-12
    );
    let expected = (-1.0_f64).exp() - (-3.0_f64).exp();
    assert!(
        (h.log_likelihood(&sample(Censor::Interval {
            lower: 1.0,
            upper: 2.0
        }))
        .unwrap()
            - expected.ln())
        .abs()
            < 1e-12
    );
    let mut rng = Random::new(1);
    let mean = (0..20000)
        .map(|_| h.sample(0.5, &[], &mut rng).unwrap())
        .sum::<f64>()
        / 20000.0;
    assert!((mean - 1.0).abs() < 0.02);
}
#[test]
fn latency_fit_uses_censor_exposure() {
    let samples = vec![
        Sample {
            features: vec![],
            censor: Censor::Exact(0.5),
            entry: 0.0,
            weight: 1.0,
        },
        Sample {
            features: vec![],
            censor: Censor::Right(0.5),
            entry: 0.0,
            weight: 1.0,
        },
    ];
    let (fit, report) = hazard(3.0)
        .fit(
            &samples,
            0.0,
            &FitOptions {
                iterations: 100,
                initial_step: 0.5,
                parameter_tolerance: 1e-7,
                objective_tolerance: 1e-12,
            },
        )
        .unwrap();
    assert!(report.converged);
    assert!((fit.log_rates[0].exp() - 1.0).abs() < 1e-5);
}
#[test]
fn shared_fifo_never_assigns_service_twice_or_fills_deeper_before_better() {
    let mut m = market();
    m.bids.get_mut(&99).unwrap().segments[0].quantity = 2;
    let a = OrderKey {
        id: 1,
        generation: 0,
    };
    let b = OrderKey {
        id: 2,
        generation: 0,
    };
    let c = OrderKey {
        id: 3,
        generation: 0,
    };
    m.post(a.clone(), 1, 99, 3).unwrap();
    m.post(b.clone(), 1, 99, 5).unwrap();
    m.post(c.clone(), 1, 98, 2).unwrap();
    let next = m
        .event_branches(
            EventKind::ConsumeBid,
            &Mark {
                quantity: 7,
                offset: 0,
            },
            &model(1.0).cancellations[0],
            &budget(),
        )
        .unwrap()
        .remove(0)
        .0;
    assert_eq!(next.remaining(&a), 0);
    assert_eq!(next.remaining(&b), 3);
    assert_eq!(next.remaining(&c), 2);
    assert_eq!(next.fills.iter().map(|f| f.quantity).sum::<i64>(), 5);
    assert_eq!(next.trades["1:99"], 7);
    assert_eq!(next.mid().unwrap(), 100.0);
}
#[test]
fn cancellation_posterior_is_hypergeometric_and_respects_own_priority() {
    let level = Level {
        segments: vec![
            Segment {
                owner: Owner::External { born: 0.0 },
                quantity: 2,
            },
            Segment {
                owner: Owner::Own(OrderKey {
                    id: 1,
                    generation: 0,
                }),
                quantity: 1,
            },
            Segment {
                owner: Owner::External { born: 0.0 },
                quantity: 2,
            },
        ],
    };
    let splits = cancellation_splits(
        &level,
        2,
        1.0,
        &Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        },
        &budget(),
    )
    .unwrap();
    assert_eq!(splits.len(), 3);
    for (split, p) in splits {
        assert_eq!(split[1], 0);
        let expected = if split[0] == 1 { 4.0 / 6.0 } else { 1.0 / 6.0 };
        assert!((p - expected).abs() < 1e-12);
    }
}
#[test]
fn no_future_observations_and_impossible_evidence_are_atomic() {
    let model = model(1e-12);
    let mut belief = Belief::new(&model, market(), &budget()).unwrap();
    let mut o = Observation {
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
        source: "joint-public".into(),
        latency_features: vec![],
    };
    belief
        .update(&model, &o, 100, &mut Random::new(2), &budget())
        .unwrap();
    assert!((belief.hypotheses.iter().map(|h| h.weight).sum::<f64>() - 1.0).abs() < 1e-12);
    let before = serde_json::to_vec(&belief).unwrap();
    o.local_sequence = 2;
    o.received_at = 0.2;
    o.depth[0].lower = 1;
    o.depth[0].upper = 1;
    assert!(
        belief
            .update(&model, &o, 100, &mut Random::new(3), &budget())
            .is_err()
    );
    assert_eq!(before, serde_json::to_vec(&belief).unwrap());
    o.source_upper = 0.3;
    assert!(
        belief
            .update(&model, &o, 100, &mut Random::new(3), &budget())
            .is_err()
    );
}
#[test]
fn warm_switch_reconstructs_memory_under_new_decay() {
    let model = model(1.0);
    let mut belief = Belief::new(&model, market(), &budget()).unwrap();
    belief.hypotheses[0]
        .history
        .push(binance_mm::joint::market::LatentEvent {
            time: 0.5,
            channel: 0,
            mark: Mark {
                quantity: 10,
                offset: 0,
            },
        });
    belief.hypotheses[0].market.time = 1.0;
    let mut changed = model.clone();
    changed.parameters[0].beta = vec![4.0];
    let warm = rewarm(&belief, &changed).unwrap();
    assert!((warm.hypotheses[0].memory.h[0][0] - 2.0 * (-2.0_f64).exp()).abs() < 1e-12);
    assert_eq!(
        warm.hypotheses[0].market.bids[&99].quantity().unwrap(),
        1000
    );
}
#[test]
fn exact_fit_optimizes_the_actual_likelihood() {
    let p = parameters(EventKind::AddBid, 1.0);
    let windows = vec![EventWindow {
        initial_mark_context: None,
        origin: 0.0,
        end: 1.0,
        initial_features: vec![0.0; 8],
        events: vec![],
        weight: 1.0,
    }];
    let (_, fit) = fit_exact(
        &p,
        &windows,
        0.0,
        &FitOptions {
            iterations: 5,
            initial_step: 0.1,
            parameter_tolerance: 1e-8,
            objective_tolerance: 1e-10,
        },
        &budget(),
    )
    .unwrap();
    assert!(fit.objective < 1.0);
    let cal = time_rescaling(&[0.2, 0.5, 1.0, 2.0]).unwrap();
    assert_eq!(cal.count, 4);
    assert!(cal.pit_ks > 0.0);
}
#[test]
fn artifact_hash_and_atomic_acceptance() {
    let model = model(1.0);
    let belief = Belief::new(&model, market(), &budget()).unwrap();
    let artifact = Artifact {
        schema: 1,
        symbol: "SYNTHETIC".into(),
        version: 1,
        observation_semantics: "joint aggregate bridge".into(),
        features: (0..8).map(|i| format!("f{i}")).collect(),
        model,
        support: Support {
            minimum_spread_ticks: 1,
            maximum_spread_ticks: 20,
            maximum_order_lots: 100,
            maximum_inventory_lots: 100,
            minimum_reference: 1.0,
            maximum_reference: 1000.0,
        },
        budget: budget(),
        evidence: Evidence {
            dataset_sha256: "a".repeat(64),
            rules_version: 1,
            reference_version: "synthetic".into(),
            training_cutoff: 1.0,
            validation_start: 2.0,
            validation_end: 3.0,
            joint_log_score: -1.0,
            tail_coverage_error: 0.1,
            action_sensitivity: 0.1,
            measured_compute_seconds: 0.01,
            own_execution_samples: 0,
            provenance: "synthetic test only".into(),
        },
        content_sha256: String::new(),
    }
    .seal()
    .unwrap();
    artifact.verify().unwrap();
    let mut corrupt = artifact.clone();
    corrupt.support.maximum_order_lots = 101;
    assert!(corrupt.verify().is_err());
    let accept = Acceptance {
        maximum_tail_error: 0.2,
        maximum_action_sensitivity: 0.2,
        maximum_compute_seconds: 0.1,
        minimum_own_execution_samples: 1,
    };
    assert!(artifact.activate(0, 1, 4.0, &accept, &belief).is_err());
    let accept = Acceptance {
        minimum_own_execution_samples: 0,
        ..accept
    };
    artifact.activate(0, 1, 4.0, &accept, &belief).unwrap();
}
#[test]
fn continuation_accounts_inventory_fees_and_funding_once() {
    let model = model(1e-12);
    let belief = Belief::new(&model, market(), &budget()).unwrap();
    let mut cfg = simulation();
    cfg.initial_inventory = 2;
    cfg.initial_cash = 9800.0;
    cfg.initial_delivered.inventory = 2;
    cfg.initial_delivered.cash = 9800.0;
    cfg.funding = vec![Funding {
        time: 0.15,
        rates: vec![(0.01, 1.0)],
    }];
    let result = control::rollout(
        &model,
        &belief.hypotheses[0],
        Plan::default(),
        &cfg,
        &mut |_: &Delivered| {
            Ok(Decision {
                plan: Plan::default(),
                next_review: None,
            })
        },
        7,
        &budget(),
    )
    .unwrap();
    // Mark wealth starts at 10000; 2 USDC funding, 2 ticks exit spread,
    // and 198*0.002 taker commission. No second markout/exit subtraction.
    assert!((result.objective - (-4.396)).abs() < 1e-8);
    assert!((result.wealth_delta + result.continuation_value - result.objective).abs() < 1e-12);
}
#[test]
fn post_cancel_race_resolves_before_exit_and_policy_sees_only_delivery() {
    let model = model(1e-12);
    let belief = Belief::new(&model, market(), &budget()).unwrap();
    let cfg = simulation();
    let plan = Plan {
        commands: vec![Command {
            id: 1,
            after_ack: vec![],
            action: Action::Post {
                key: OrderKey {
                    id: 1,
                    generation: 0,
                },
                side: 1,
                price: 99,
                lots: 10,
            },
        }],
    };
    let result = control::rollout(
        &model,
        &belief.hypotheses[0],
        plan,
        &cfg,
        &mut |state: &Delivered| {
            assert_eq!(state.inventory, 0);
            assert!(!state.bids.is_empty());
            Ok(Decision {
                plan: Plan::default(),
                next_review: None,
            })
        },
        9,
        &budget(),
    )
    .unwrap();
    assert_eq!(result.objective, 0.0);
    assert_eq!(result.requests, 2);
}
#[test]
fn full_integer_joint_search_finds_disconnected_synergy_and_timeout_is_honest() {
    let axes = vec![
        IntegerAxis { lower: 0, upper: 5 },
        IntegerAxis { lower: 0, upper: 5 },
    ];
    let objective = |x: &[i64]| {
        Ok(Some(if x == [4, 5] {
            100.0
        } else {
            -(x[0] + x[1]) as f64
        }))
    };
    let best =
        control::anytime_search(&axes, &[0, 0], 100, Duration::from_secs(1), objective).unwrap();
    assert_eq!(best.point, vec![4, 5]);
    assert!(best.complete);
    assert_eq!(best.evaluated, 36);
    let limited =
        control::anytime_search(&axes, &[0, 0], 3, Duration::from_secs(1), objective).unwrap();
    assert!(!limited.complete);
    assert_eq!(limited.search_gap, None);
    assert!(limited.next_unsearched.is_some());
}
#[test]
fn bellman_uses_incremental_boundary_and_semimarkov_time() {
    let states = vec![vec![
        FiniteAction {
            transitions: vec![Transition {
                next: 0,
                probability: 1.0,
                wealth_delta: 2.0,
                duration: 1.0,
            }],
        },
        FiniteAction {
            transitions: vec![Transition {
                next: 0,
                probability: 1.0,
                wealth_delta: 3.0,
                duration: 3.0,
            }],
        },
    ]];
    let solved = control::finite_bellman(&states, &[-5.0], 2, 1.0).unwrap();
    assert_eq!(solved.values[2][0], -3.0);
    assert_eq!(solved.policy[1][0], 0);
    let grid = ValueGrid {
        axes: vec![vec![0.0, 1.0], vec![0.0, 2.0]],
        values: vec![0.0, 2.0, 1.0, 3.0],
        empirical_error: 0.1,
    };
    assert_eq!(grid.interpolate(&[0.5, 1.0]).unwrap(), (1.5, 0.1));
    assert!(grid.interpolate(&[2.0, 1.0]).is_err());
}

#[test]
fn sparse_joint_ctmc_matches_erlang_fill_and_reports_support_mass() {
    use binance_mm::joint::ctmc::{self, FrozenEvent, RatedEvent};
    let mut m = market();
    m.bids.get_mut(&99).unwrap().segments[0].quantity = 1;
    let key = OrderKey {
        id: 10,
        generation: 0,
    };
    m.post(key.clone(), 1, 99, 1).unwrap();
    let generator = ctmc::build(
        &m,
        &[RatedEvent {
            rate: 2.0,
            event: FrozenEvent::Market {
                kind: EventKind::ConsumeBid,
                mark: Mark {
                    quantity: 1,
                    offset: 0,
                },
            },
        }],
        &model(1.0).cancellations[0],
        &budget(),
        |before, _, after| Ok((before.remaining(&key) - after.remaining(&key)) as f64),
    )
    .unwrap();
    let result = generator.propagate(1.0, 1e-11, 10000).unwrap();
    let full: f64 = generator
        .states
        .iter()
        .enumerate()
        .filter(|(_, s)| s.remaining(&key) == 0)
        .map(|(i, _)| result.probabilities[i])
        .sum();
    let expected = 1.0 - 3.0 * (-2.0_f64).exp();
    assert!((full - expected).abs() < 1e-10);
    assert!((result.expected_reward - expected).abs() < 1e-9);
    assert_eq!(result.unsupported_mass, 0.0);
    assert!(
        (1.0 - result.probabilities.iter().sum::<f64>()).abs()
            <= result.poisson_error_bound + 1e-14
    );
    let bounded = ctmc::build(
        &m,
        &[RatedEvent {
            rate: 2.0,
            event: FrozenEvent::Market {
                kind: EventKind::ConsumeBid,
                mark: Mark {
                    quantity: 1,
                    offset: 0,
                },
            },
        }],
        &model(1.0).cancellations[0],
        &Budget {
            states: 1,
            ..budget()
        },
        |_, _, _| Ok(0.0),
    )
    .unwrap();
    let truncated = bounded.propagate(1.0, 1e-11, 1000).unwrap();
    assert!((truncated.unsupported_mass - (1.0 - (-2.0_f64).exp())).abs() < 1e-10);
}

#[test]
fn hidden_switching_is_the_same_continuous_kernel_in_prediction() {
    let mut mdl = model(1e-12);
    mdl.parameters.push(mdl.parameters[0].clone());
    mdl.prior = vec![1.0, 0.0];
    mdl.transition = vec![vec![0.0, 1.0], vec![1.0, 0.0]];
    mdl.change_rates = vec![0.0, 0.0];
    mdl.state_rates = vec![1.0, 1.0];
    mdl.cancellations.push(mdl.cancellations[0].clone());
    mdl.deliveries.push(mdl.deliveries[0].clone());
    let belief = Belief::new(&mdl, market(), &budget()).unwrap();
    let mut at_one = 0;
    for seed in 0..5000 {
        let mut h = belief.hypotheses[0].clone();
        binance_mm::joint::inference::advance_kernel(
            &mdl,
            &mut h,
            1.0,
            &mut Random::new(seed),
            &budget(),
        )
        .unwrap();
        at_one += usize::from(h.parameter == 1);
    }
    assert!((at_one as f64 / 5000.0 - (1.0 - (-2.0_f64).exp()) / 2.0).abs() < 0.025);
}

#[test]
fn mpc_compiles_legal_lots_and_holds_incumbent_on_independent_zero_edge() {
    use binance_mm::joint::mpc::{self, Continuation, Dependencies, Domain, Request, Slot};
    let mdl = model(1e-12);
    let belief = Belief::new(&mdl, market(), &budget()).unwrap();
    let rules = binance_protocol::rules::LimitRules {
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
    };
    let dependencies = Dependencies {
        book: 1,
        private: 1,
        account: 1,
        rules: 1,
        model: 1,
        mandate: 1,
    };
    let request = Request {
        dependencies: dependencies.clone(),
        expires_at: 1.0,
        domain: Domain {
            rules,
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
    };
    let proposal = mpc::solve(&mdl, &belief, &request, &budget()).unwrap();
    assert!(proposal.search.complete);
    assert!(proposal.retained_incumbent);
    assert!(proposal.plan.commands.is_empty());
    assert_eq!(proposal.holdout.mean, 0.0);
    proposal.check_versions(&dependencies, 0.5).unwrap();
    assert!(
        proposal
            .check_versions(
                &Dependencies {
                    book: 2,
                    ..dependencies
                },
                0.5
            )
            .is_err()
    );
    let bad = Request {
        holdout_seeds: vec![1, 3],
        ..request
    };
    assert!(mpc::solve(&mdl, &belief, &bad, &budget()).is_err());
}

#[test]
fn standalone_model_job_roundtrips_nonempty_trade_maps() {
    use binance_mm::joint::job::Job;
    let mut initial = market();
    initial.trades.insert("1:99".into(), 7);
    let job = Job::Infer {
        model: model(1e-12),
        initial,
        observations: vec![],
        paths: 10,
        seed: 1,
        budget: budget(),
    };
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("job.json");
    let output = directory.path().join("result.json");
    std::fs::write(&input, serde_json::to_vec(&job).unwrap()).unwrap();
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_joint-model"))
        .args([
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--maximum-input-bytes",
            "100000",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(
        value["belief"]["hypotheses"][0]["market"]["trades"]["1:99"],
        7
    );
}

#[test]
fn ctmc_reward_truncation_has_its_own_units_and_bound() {
    use binance_mm::joint::ctmc::SparseGenerator;
    for rate in [1e9, -1e9] {
        let generator = SparseGenerator {
            states: vec![market()],
            rows: vec![BTreeMap::from([(1, 1.0)]), BTreeMap::new()],
            outside: 1,
            reward_rates: vec![rate, rate],
        };
        let result = generator.propagate(2.0, 0.1, 100).unwrap();
        let error = (result.expected_reward - 2.0 * rate).abs();
        assert!(error > result.poisson_error_bound);
        assert!(error <= result.reward_error_bound);
        assert!(result.reward_error_bound < 2.0 * rate.abs());
    }
    let bad = SparseGenerator {
        states: vec![market()],
        rows: vec![BTreeMap::new()],
        outside: 0,
        reward_rates: vec![f64::NAN],
    };
    assert!(bad.propagate(1.0, 0.1, 100).is_err());
}

#[test]
fn conditional_marks_normalize_across_offsets_and_geometric_tail() {
    let l = MarkLaw {
        bins: vec![
            MarkBin {
                lower: 1,
                upper: 3,
                offset: 0,
                probability: 0.3,
            },
            MarkBin {
                lower: 1,
                upper: 3,
                offset: -1,
                probability: 0.3,
            },
        ],
        tail_start: 4,
        tail_probability: 0.4,
        tail_success: 0.5,
        tail_offset: 0,
    };
    let bounds = BTreeMap::from([(0, 5), (-1, 1)]);
    // 0.3 finite mass + 0.1 at offset -1 + 0.4*(1-0.5^2).
    assert!((l.bounded_mass(&bounds).unwrap() - 0.7).abs() < 1e-12);
    let total: f64 = [(0, 5), (-1, 1)]
        .into_iter()
        .flat_map(|(offset, max)| (1..=max).map(move |quantity| Mark { quantity, offset }))
        .map(|m| l.bounded_log_probability(&m, &bounds).unwrap().exp())
        .sum();
    assert!((total - 1.0).abs() < 1e-12);
    assert_eq!(
        l.bounded_log_probability(
            &Mark {
                quantity: 6,
                offset: 0
            },
            &bounds
        )
        .unwrap(),
        f64::NEG_INFINITY
    );
    let mut counts = BTreeMap::new();
    let mut rng = Random::new(19);
    for _ in 0..30000 {
        let m = l.sample_bounded(&bounds, &mut rng).unwrap();
        assert!(m.quantity <= bounds[&m.offset]);
        *counts.entry((m.offset, m.quantity)).or_insert(0) += 1;
    }
    // Independent PMF for q=4 in the truncated geometric tail.
    assert!((f64::from(counts[&(0, 4)]) / 30000.0 - 0.2 / 0.7).abs() < 0.015);
    assert!(l.sample_bounded(&BTreeMap::new(), &mut rng).is_err());
}

#[test]
fn physical_cancellation_never_clips_or_removes_own_liquidity() {
    let mut m = market();
    m.bids.get_mut(&99).unwrap().segments[0].quantity = 2;
    let key = OrderKey {
        id: 7,
        generation: 0,
    };
    m.post(key.clone(), 1, 99, 10).unwrap();
    let before = serde_json::to_vec(&m).unwrap();
    let cancel = model(1.0).cancellations[0].clone();
    assert!(
        m.event_branches(
            EventKind::RemoveBid,
            &Mark {
                quantity: 3,
                offset: 0
            },
            &cancel,
            &budget()
        )
        .is_err()
    );
    assert_eq!(before, serde_json::to_vec(&m).unwrap());
    assert!(
        m.event_branches(
            EventKind::RemoveBid,
            &Mark {
                quantity: 1,
                offset: 1
            },
            &cancel,
            &budget()
        )
        .is_err()
    );
    let next = m
        .event_branches(
            EventKind::RemoveBid,
            &Mark {
                quantity: 2,
                offset: 0,
            },
            &cancel,
            &budget(),
        )
        .unwrap()
        .remove(0)
        .0;
    assert_eq!(next.remaining(&key), 10);
    assert_eq!(next.bids[&99].external().unwrap(), 0);
    let p = parameters(EventKind::RemoveBid, 100.0);
    let mut memory = Memory::empty(&p, 0.0).unwrap();
    // The best level is still present with own liquidity only: no cancellable
    // quantity, hence neither a fictional event nor Hawkes excitation occurs.
    let event = binance_mm::joint::market::next_event(
        &p,
        &mut memory,
        &next,
        1.0,
        &mut Random::new(2),
        &budget(),
    )
    .unwrap();
    assert!(event.is_none());
    assert_eq!(memory.h[0][0], 0.0);
    assert_eq!(memory.time, 1.0);
}

#[test]
fn cancellation_sampler_and_exact_likelihood_share_normalizer() {
    use binance_mm::joint::hawkes::exact_nll_with_context;
    let mut p = parameters(EventKind::RemoveBid, 2.0);
    p.excitation[0][0][0] = 0.0;
    let mut m = market();
    m.bids.get_mut(&99).unwrap().segments[0].quantity = 2;
    let context = m.mark_context(&p).unwrap();
    let after = m
        .event_branches(
            EventKind::RemoveBid,
            &Mark {
                quantity: 1,
                offset: 0,
            },
            &model(1.0).cancellations[0],
            &budget(),
        )
        .unwrap()
        .remove(0)
        .0;
    let features = m.features().unwrap();
    let event = ExactEvent {
        time: 0.2,
        channel: 0,
        mark: Mark {
            quantity: 1,
            offset: 0,
        },
        features_after: after.features().unwrap(),
        mark_context_after: Some(after.mark_context(&p).unwrap()),
    };
    let nll = exact_nll_with_context(&p, &features, 0.0, 0.5, &[event], Some(&context)).unwrap();
    // Integral 2*0.5 minus log(2) minus log(1/2) = 1.
    assert!((nll - 1.0).abs() < 1e-12);
    assert!(exact_nll(&p, &features, 0.0, 0.5, &[]).is_err());
    let mut one = 0;
    let mut rng = Random::new(37);
    for _ in 0..10000 {
        let mut memory = Memory::empty(&p, 0.0).unwrap();
        let e =
            binance_mm::joint::market::next_event(&p, &mut memory, &m, 20.0, &mut rng, &budget())
                .unwrap()
                .unwrap();
        assert!(e.mark.quantity <= 2);
        one += usize::from(e.mark.quantity == 1);
    }
    assert!((one as f64 / 10000.0 - 0.5).abs() < 0.02);
}

#[test]
fn missing_cancellation_context_and_empty_exposure_have_distinct_semantics() {
    use binance_mm::joint::hawkes::{MarkContext, exact_nll_with_context};
    let p = parameters(EventKind::RemoveBid, 20.0);
    let features = vec![0.0; 8];
    let empty = MarkContext {
        bounds: vec![Some(BTreeMap::new())],
    };
    assert_eq!(
        exact_nll_with_context(&p, &features, 0.0, 5.0, &[], Some(&empty)).unwrap(),
        0.0
    );
    assert!(exact_nll_with_context(&p, &features, 0.0, 5.0, &[], None).is_err());
    let bad = MarkContext {
        bounds: vec![Some(BTreeMap::from([(0, -1)]))],
    };
    assert!(bad.enabled(&p).is_err());
}

#[test]
fn bounded_geometric_tail_retains_tiny_supported_mass_without_enumeration() {
    let l = MarkLaw {
        bins: vec![],
        tail_start: 1,
        tail_probability: 1.0,
        tail_success: 1e-14,
        tail_offset: 0,
    };
    let bounds = BTreeMap::from([(0, 2)]);
    let mass = l.bounded_mass(&bounds).unwrap();
    assert!(mass > 0.0);
    assert!((mass - 2e-14).abs() < 1e-26);
    let mut rng = Random::new(77);
    for _ in 0..1000 {
        let m = l.sample_bounded(&bounds, &mut rng).unwrap();
        assert!([1, 2].contains(&m.quantity));
    }
}

#[test]
fn state_dependent_ctmc_reconditions_marks_after_each_cancellation() {
    use binance_mm::joint::ctmc::{FrozenEvent, build_from_model, compile_model_events};
    let mut p = parameters(EventKind::RemoveBid, 2.0);
    p.excitation[0][0][0] = 0.0;
    let mut m = market();
    m.bids.get_mut(&99).unwrap().segments[0].quantity = 2;
    let key = OrderKey {
        id: 19,
        generation: 0,
    };
    m.post(key.clone(), 1, 99, 1).unwrap();
    let memory = Memory::empty(&p, 0.0).unwrap();
    let cancellation = model(1.0).cancellations[0].clone();
    let full = compile_model_events(&m, &p, &memory, &[2], &budget()).unwrap();
    assert!((full.iter().map(|e| e.rate).sum::<f64>() - 2.0).abs() < 1e-12);
    let truncated = compile_model_events(&m, &p, &memory, &[1], &budget()).unwrap();
    let outside: f64 = truncated
        .iter()
        .filter(|e| matches!(e.event, FrozenEvent::OutsideSupport))
        .map(|e| e.rate)
        .sum();
    assert!((outside - 1.0).abs() < 1e-12);
    let generator = build_from_model(
        &m,
        &p,
        &memory,
        &cancellation,
        &[2],
        &budget(),
        |_, _, _| Ok(0.0),
    )
    .unwrap();
    let propagated = generator.propagate(1.0, 1e-11, 10000).unwrap();
    let mean_external: f64 = generator
        .states
        .iter()
        .enumerate()
        .map(|(i, s)| s.bids[&99].external().unwrap() as f64 * propagated.probabilities[i])
        .sum();
    // States: 2 -> 1 at rate 1, 2 -> 0 at rate 1, 1 -> 0 at rate 2.
    assert!((mean_external - 3.0 * (-2.0_f64).exp()).abs() < 1e-10);
    for state in &generator.states {
        assert_eq!(state.remaining(&key), 1);
    }
    assert!(propagated.unsupported_mass < 1e-12);
}

#[test]
fn duplicate_aggregate_keys_are_rejected_before_posterior_changes() {
    let model = model(1e-12);
    let mut belief = Belief::new(&model, market(), &budget()).unwrap();
    let before = serde_json::to_vec(&belief).unwrap();
    let evidence = DepthEvidence {
        side: 1,
        price: 99,
        lower: 1000,
        upper: 1000,
    };
    let observation = Observation {
        local_sequence: 1,
        received_at: 0.1,
        source_lower: 0.0,
        source_upper: 0.0,
        depth: vec![evidence.clone(), evidence],
        trades: vec![],
        private: vec![],
        source: "public".into(),
        latency_features: vec![],
    };
    assert!(
        belief
            .update(&model, &observation, 10, &mut Random::new(1), &budget())
            .unwrap_err()
            .contains("duplicate evidence")
    );
    assert_eq!(before, serde_json::to_vec(&belief).unwrap());
}

#[test]
fn hidden_model_rejects_nonfinite_cancellation_law() {
    let mut model = model(1.0);
    model.cancellations[0].age_coefficient = f64::NAN;
    assert!(model.validate(&budget()).is_err());
    model.cancellations[0].age_coefficient = 0.0;
    model.cancellations[0].rank_coefficient = f64::INFINITY;
    assert!(model.validate(&budget()).is_err());
}
