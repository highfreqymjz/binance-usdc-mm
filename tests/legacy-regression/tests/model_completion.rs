use binance_mm::joint::{
    Budget,
    decision::{self, Policy, Settings},
    direct::{self, Config, FitRequest},
    evidence::{self, LotScenario},
    latency::Censor,
    numeric::{FitOptions, Random},
    outcome::{Action, Episode, Mark, State, Status, Step},
};
fn budget() -> Budget {
    Budget {
        events: 10000,
        states: 10000,
        iterations: 1000,
        tolerance: 1e-8,
    }
}
fn state(time: f64) -> State {
    State {
        symbol: "SYNTHETICUSDC".into(),
        time,
        status: Status::Absent,
        side: 0,
        order_price: 0,
        order_lots: 0,
        remaining: 0,
        cumulative: 0,
        inventory: 0,
        cash: 1000.0,
        mark_price: 100.0,
        close_value: 0.0,
        order_age: 0.0,
        pending_commands: 0,
        unresolved_cash: false,
        features: vec![100.0],
    }
}
fn mark(status: Status, fill: i64, price: f64, next_mark: f64, close_value: f64) -> Mark {
    Mark {
        status,
        fill_lots: fill,
        fill_price: price,
        fee: 0.0,
        exit_lots: 0,
        exit_price: 0.0,
        exit_fee: 0.0,
        other_cash: 0.0,
        mark_price: next_mark,
        close_value,
        features: vec![next_mark],
        pending_commands: 0,
        unresolved_cash: false,
        reason: "synthetic fixture".into(),
    }
}
fn episode(id: usize, start: f64, lots: i64, kind: usize) -> Episode {
    let mut s = state(start);
    let mut steps = Vec::new();
    let action = Action::Post {
        side: 1,
        price: 100,
        lots,
    };
    let m = match kind {
        0 => mark(
            if lots == 1 {
                Status::Filled
            } else {
                Status::Partial
            },
            1,
            100.0,
            101.0,
            101.0,
        ),
        1 => mark(Status::Filled, lots, 100.0, 97.0, 97.0 * lots as f64),
        _ => mark(Status::Rejected, 0, 0.0, 100.0, 0.0),
    };
    let after = m.apply(&s, &action, 1.0, 1.0).unwrap();
    steps.push(Step {
        state: s,
        action,
        waiting: Censor::Exact(1.0),
        outcome: Some(m),
    });
    s = after;
    if s.status == Status::Partial {
        let m = mark(Status::Canceled, 0, 0.0, 101.0, 101.0);
        let after = m.apply(&s, &Action::Cancel, 1.0, 1.0).unwrap();
        steps.push(Step {
            state: s,
            action: Action::Cancel,
            waiting: Censor::Exact(1.0),
            outcome: Some(m),
        });
        s = after;
    }
    if s.inventory != 0 {
        let mut m = mark(s.status, 0, 0.0, s.mark_price, 0.0);
        m.exit_lots = s.inventory;
        m.exit_price = s.mark_price;
        let after = m.apply(&s, &Action::Exit, 1.0, 1.0).unwrap();
        steps.push(Step {
            state: s,
            action: Action::Exit,
            waiting: Censor::Exact(1.0),
            outcome: Some(m),
        });
        s = after;
    }
    Episode {
        id: format!("{id}-{start}-{lots}"),
        policy_version: "fixture-pi0".into(),
        rules_version: 1,
        fee_version: "synthetic-zero-fee".into(),
        source_sha256: "a".repeat(64),
        time_block: if start < 50.0 { "train" } else { "selection" }.into(),
        steps,
        final_state: s,
        censor_reason: None,
        gap: false,
    }
}
fn request() -> FitRequest {
    let mut episodes = Vec::new();
    for (start, n) in [(0.0, 10), (100.0, 10)] {
        for lots in [1, 2] {
            for i in 0..n {
                episodes.push(episode(
                    i,
                    start,
                    lots,
                    if i < 5 {
                        0
                    } else if i == 5 {
                        1
                    } else {
                        2
                    },
                ));
            }
        }
    }
    FitRequest {
        symbol: "SYNTHETICUSDC".into(),
        version: "fixture-v1".into(),
        policy_version: "fixture-pi0".into(),
        rules_version: 1,
        fee_version: "synthetic-zero-fee".into(),
        tick_lot_value: 1.0,
        feature_names: vec!["available_mark".into()],
        episodes,
        data_kind: direct::DataKind::Synthetic,
        training_cutoff: 50.0,
        purge_seconds: 5.0,
        validation_end: 110.0,
        candidates: vec![Config {
            hazard_knots: vec![0.0],
            feature_knots: vec![vec![]],
            ridge: 0.0001,
            pseudocount: 0.001,
            options: FitOptions {
                iterations: 200,
                initial_step: 0.5,
                parameter_tolerance: 1e-5,
                objective_tolerance: 1e-8,
            },
        }],
    }
}
#[test]
fn marginal_lot_counterexample_keeps_fill_conditioned_adverse_selection() {
    let r = evidence::marginal_lots(
        &[
            LotScenario {
                probability: 0.5,
                filled_lot_net_values: vec![1.0],
            },
            LotScenario {
                probability: 0.1,
                filled_lot_net_values: vec![-3.0, -3.0],
            },
            LotScenario {
                probability: 0.4,
                filled_lot_net_values: vec![],
            },
        ],
        2,
    )
    .unwrap();
    assert!((r.expected_total_by_size[1] - 0.2).abs() < 1e-12);
    assert!((r.expected_total_by_size[2] + 0.1).abs() < 1e-12);
    assert!((r.marginal_value[1] + 0.3).abs() < 1e-12);
    assert!((r.conditional_value[1].unwrap() + 3.0).abs() < 1e-12);
}
#[test]
fn direct_fit_predict_and_solve_use_complete_multistate_episodes() {
    let fitted = direct::fit(&request(), &budget()).unwrap();
    assert_eq!(fitted.selection[0].validation.unsupported_rows, 0);
    assert!(fitted.validation_is_selection_data);
    let policy = Policy {
        version: "fixture-pi0".into(),
        cancel_at_order_age: 1e6,
        cancel_after_partial: true,
        session_end: 1e4,
        resolution_end: 2e4,
    };
    let settings = Settings {
        seeds: (0..3000).collect(),
        tail_alpha: 0.9,
        protected_wealth: 1000.0,
        operating_cost_per_second: 0.0,
    };
    let one = Action::Post {
        side: 1,
        price: 100,
        lots: 1,
    };
    let two = Action::Post {
        side: 1,
        price: 100,
        lots: 2,
    };
    let a = decision::evaluate(
        &fitted.model,
        &state(200.0),
        &one,
        &Action::Wait,
        &policy,
        &settings,
        &budget(),
    )
    .unwrap();
    let b = decision::evaluate(
        &fitted.model,
        &state(200.0),
        &two,
        &Action::Wait,
        &policy,
        &settings,
        &budget(),
    )
    .unwrap();
    assert!((a.value.mean - 0.2).abs() < 0.13, "{}", a.value.mean);
    assert!((b.value.mean + 0.1).abs() < 0.16, "{}", b.value.mean);
    assert!(a.value.mean > b.value.mean);
    assert!(a.paths.iter().all(|p| p.terminal.resolved()));
    let mut holdout = settings.clone();
    holdout.seeds = (5000..8000).collect();
    let r = decision::Request {
        dependencies: binance_mm::joint::mpc::Dependencies {
            book: 1,
            private: 1,
            account: 1,
            rules: 1,
            model: 1,
            mandate: 1,
        },
        expires_at: 500.0,
        policy,
        initial: state(200.0),
        baseline: Action::Wait,
        candidates: vec![one.clone(), two],
        search: settings,
        holdout,
        maximum_evaluations: 2,
        deadline_millis: 30000,
        standard_error_multiple: 1.0,
        minimum_improvement: 0.0,
        remaining_tail_budget: 100.0,
    };
    let proposal = decision::solve(&[&fitted.model], &r, &budget()).unwrap();
    assert_eq!(proposal.action, one);
    assert!(!proposal.retained_baseline);
    proposal
        .check_versions(
            &r.dependencies,
            &proposal.model_hashes,
            &r.policy.version,
            300.0,
        )
        .unwrap();
    assert!(
        proposal
            .check_versions(
                &r.dependencies,
                &proposal.model_hashes,
                &r.policy.version,
                501.0
            )
            .is_err()
    );
    assert!(
        proposal
            .check_versions(
                &r.dependencies,
                &["changed".into()],
                &r.policy.version,
                300.0
            )
            .is_err()
    );
    assert_eq!(proposal.search_comparisons.len(), 2);

    assert!(
        proposal.comparisons[0].by_model[0]
            .paired_improvement
            .standard_error
            > 0.0
    );
}
#[test]
fn labels_reject_future_backfill_policy_mixing_and_missing_economic_legs() {
    let mut e = episode(1, 0.0, 2, 0);
    e.validate(1.0).unwrap();
    e.steps[1].state.features[0] = 999.0;
    assert!(e.validate(1.0).is_err());
    let mut r = request();
    r.episodes[0].policy_version = "another policy".into();
    assert!(direct::fit(&r, &budget()).is_err());
    let mut e = episode(0, 0.0, 1, 0);
    e.steps.pop();
    e.final_state = e.steps[0]
        .outcome
        .as_ref()
        .unwrap()
        .apply(&e.steps[0].state, &e.steps[0].action, 1.0, 1.0)
        .unwrap();
    assert!(e.validate(1.0).is_err());
    e.censor_reason = Some("end of capture with inventory".into());
    e.validate(1.0).unwrap();
}
#[test]
fn direct_support_and_artifact_changes_fail_explicitly() {
    use binance_mm::joint::outcome::Predictor;
    let mut model = direct::fit(&request(), &budget()).unwrap().model;
    let mut rng = Random::new(7);
    let unsupported = Action::Post {
        side: 1,
        price: 100,
        lots: 3,
    };
    assert!(
        model
            .sample(&state(0.0), &unsupported, 0.0, &mut rng)
            .is_err()
    );
    let mut s = state(0.0);
    s.features[0] = 101.0;
    assert!(
        model
            .sample(
                &s,
                &Action::Post {
                    side: 1,
                    price: 100,
                    lots: 1
                },
                0.0,
                &mut rng
            )
            .is_err()
    );
    model.cells[0].waiting.log_rates[0] += 0.1;
    assert!(model.verify().is_err());
}
#[test]
fn partial_price_move_cancel_race_and_unknown_do_not_erase_risk() {
    let a = Action::Post {
        side: 1,
        price: 100,
        lots: 3,
    };
    let s = mark(Status::Partial, 1, 100.0, 99.0, 98.0)
        .apply(&state(0.0), &a, 1.0, 1.0)
        .unwrap();
    assert_eq!((s.remaining, s.inventory), (2, 1));
    let moved = mark(Status::Partial, 0, 0.0, 98.0, 97.0)
        .apply(&s, &Action::Keep, 1.0, 1.0)
        .unwrap();
    assert_eq!(moved.remaining, 2);
    let mut unknown = mark(Status::Unknown, 1, 100.0, 98.0, 194.0);
    unknown.pending_commands = 1;
    let s = unknown.apply(&moved, &Action::Cancel, 1.0, 1.0).unwrap();
    assert_eq!((s.remaining, s.inventory), (1, 2));
    assert!(!s.resolved());
    assert!(
        mark(Status::Rejected, 0, 0.0, 98.0, 194.0)
            .apply(&s, &Action::Wait, 1.0, 1.0)
            .is_err()
    );
    let mut late = state(0.0);
    late.unresolved_cash = true;
    assert!(!late.resolved());
    let mut fee = mark(Status::Absent, 0, 0.0, 100.0, 0.0);
    fee.other_cash = -0.5;
    let final_state = fee.apply(&late, &Action::Wait, 1.0, 1.0).unwrap();
    assert_eq!(final_state.cash, 999.5);
    assert!(final_state.resolved());
}
#[test]
fn right_censor_keeps_unknown_liability_and_is_used_as_survival() {
    let mut s = state(0.0);
    s.status = Status::Unknown;
    s.side = 1;
    s.order_price = 100;
    s.order_lots = 2;
    s.remaining = 2;
    s.pending_commands = 1;
    let mut after = s.clone();
    after.time = 5.0;
    after.order_age = 5.0;
    let e = Episode {
        id: "unknown".into(),
        policy_version: "fixture-pi0".into(),
        rules_version: 1,
        fee_version: "synthetic-zero-fee".into(),
        source_sha256: "a".repeat(64),
        time_block: "train".into(),
        steps: vec![Step {
            state: s,
            action: Action::Wait,
            waiting: Censor::Right(5.0),
            outcome: None,
        }],
        final_state: after,
        censor_reason: Some("connection gap".into()),
        gap: false,
    };
    e.validate(1.0).unwrap();
    assert_eq!(e.final_state.remaining, 2);
    let mut r = request();
    r.episodes.push(e);
    let fitted = direct::fit(&r, &budget()).unwrap();
    assert!(
        fitted
            .model
            .cells
            .iter()
            .any(|c| c.censored == 1 && c.events == 0)
    );
}
#[test]
fn shared_job_fits_and_emits_model() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("job.json");
    let output = tmp.path().join("model.json");
    std::fs::write(
        &input,
        include_bytes!("../../../examples/fit-observed-local.json"),
    )
    .unwrap();
    let job: mm_core::joint::job::Job =
        serde_json::from_slice(&std::fs::read(&input).unwrap()).unwrap();
    std::fs::write(&output, serde_json::to_vec(&job.run().unwrap()).unwrap()).unwrap();
    let model: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(model["training_score"]["events"], 4);
    let rate =
        model["model"]["modes"][0]["flows"][0]["observations"][0]["kernel"][0][0]["intercept"]
            .as_f64()
            .unwrap();
    assert!((rate - 1.6).abs() < 1e-4);
}

#[test]
fn final_holdout_is_separate_from_selection_and_future_models_cannot_decide() {
    use binance_mm::joint::outcome::Predictor;
    let model = direct::fit(&request(), &budget()).unwrap().model;
    assert!(direct::holdout(&model, &request().episodes, 0.0).is_err());
    let mut final_data = Vec::new();
    for time in [200.0, 300.0] {
        for n in [1, 2] {
            for i in 0..10 {
                let mut e = episode(
                    i,
                    time,
                    n,
                    if i < 5 {
                        0
                    } else if i == 5 {
                        1
                    } else {
                        2
                    },
                );
                e.time_block = format!("final-{time}");
                final_data.push(e);
            }
        }
    }
    let report = direct::holdout(&model, &final_data, 5.0).unwrap();
    assert_eq!(report.independent_time_blocks, 2);
    assert_eq!(report.score.unsupported_rows, 0);
    assert!(matches!(report.data_kind, direct::DataKind::Synthetic));
    assert!(report.block_mean_score.is_some());
    assert!(
        model
            .sample(
                &state(1.0),
                &Action::Post {
                    side: 1,
                    price: 100,
                    lots: 1
                },
                0.0,
                &mut Random::new(1)
            )
            .is_err()
    );
}
#[test]
fn direct_candidates_count_missing_integer_sizes_instead_of_extrapolating() {
    use binance_protocol::{Units, rules::LimitRules};
    let model = direct::fit(&request(), &budget()).unwrap().model;
    let rules = LimitRules {
        symbol: "SYNTHETICUSDC".into(),
        version: 1,
        units: Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
        min_price: 1,
        max_price: 1000,
        min_quantity: 1,
        max_quantity: 1000,
        min_notional_product_atoms: 0,
    };
    let domain =
        direct::actions(&model, &state(200.0), &rules, 1, (100, 100), 10, &budget()).unwrap();
    assert_eq!(domain.legal_new_orders, 10);
    assert_eq!(domain.unsupported_new_orders, 8);
    assert!(!domain.search_gap_known);
    assert!(domain.supported.contains(&Action::Post {
        side: 1,
        price: 100,
        lots: 1
    }));
    assert!(!domain.supported.contains(&Action::Post {
        side: 1,
        price: 100,
        lots: 3
    }));
}
#[test]
fn robust_comparison_uses_same_model_differences_and_reports_rank_reversal() {
    use binance_mm::joint::outcome::{Boundary, Predictor};
    struct Toy(bool);
    impl Predictor for Toy {
        fn version(&self) -> &str {
            if self.0 { "theta1" } else { "theta2" }
        }
        fn policy_version(&self) -> &str {
            "fixture-pi0"
        }
        fn unit(&self) -> f64 {
            1.0
        }
        fn sample(
            &self,
            s: &State,
            a: &Action,
            _: f64,
            _: &mut Random,
        ) -> Result<Boundary, String> {
            let mut m = mark(s.status, 0, 0.0, 100.0, 0.0);
            match a {
                Action::Post { lots, .. } => {
                    m.status = Status::Filled;
                    m.fill_lots = *lots;
                    m.fill_price = 100.0;
                    m.close_value = 100.0 * *lots as f64;
                    m.other_cash = match (self.0, *lots) {
                        (true, 1) => 0.0,
                        (true, 2) => 1.0,
                        (false, 1) => 100.0,
                        _ => 99.0,
                    };
                }
                Action::Exit => {
                    m.exit_lots = s.inventory;
                    m.exit_price = 100.0;
                }
                _ => {}
            }
            Ok(Boundary {
                elapsed: 0.1,
                mark: m,
            })
        }
    }
    let cfg = Settings {
        seeds: vec![1, 2, 3],
        tail_alpha: 0.9,
        protected_wealth: 1000.0,
        operating_cost_per_second: 0.0,
    };
    let mut holdout = cfg.clone();
    holdout.seeds = vec![4, 5, 6];
    let baseline = Action::Post {
        side: 1,
        price: 100,
        lots: 1,
    };
    let candidate = Action::Post {
        side: 1,
        price: 100,
        lots: 2,
    };
    let r = decision::Request {
        dependencies: binance_mm::joint::mpc::Dependencies {
            book: 1,
            private: 1,
            account: 1,
            rules: 1,
            model: 1,
            mandate: 1,
        },
        expires_at: 500.0,
        policy: Policy {
            version: "fixture-pi0".into(),
            cancel_at_order_age: 100.0,
            cancel_after_partial: true,
            session_end: 10.0,
            resolution_end: 20.0,
        },
        initial: state(0.0),
        baseline: baseline.clone(),
        candidates: vec![candidate],
        search: cfg,
        holdout,
        maximum_evaluations: 1,
        deadline_millis: 1000,
        standard_error_multiple: 2.0,
        minimum_improvement: 0.0,
        remaining_tail_budget: 1000.0,
    };
    let proposal = decision::solve(&[&Toy(true), &Toy(false)], &r, &budget()).unwrap();
    assert_eq!(proposal.action, baseline);
    assert!(proposal.decision_unidentified);
    assert!(proposal.retained_baseline);
}
#[test]
fn account_report_includes_waits_and_subtracts_transfers_costs_but_not_fees_twice() {
    use evidence::Window;
    let first = Window {
        id: "a".into(),
        block: "block1".into(),
        policy_version: "pi0".into(),
        source_sha256: "a".repeat(64),
        start: 0.0,
        end: 10.0,
        start_mark_wealth: 1000.0,
        end_mark_wealth: 1105.0,
        start_close_wealth: 999.0,
        end_close_wealth: 1103.0,
        external_net_inflow: 100.0,
        operating_cost: 1.0,
        realized_fees: 2.0,
        realized_funding: -1.0,
        all_execution_notional: 1000.0,
        capital_seconds: 100.,
        absolute_inventory_seconds: 10.,
        downtime_seconds: 2.,
        decisions: 10,
        wait_decisions: 7,
        requests: 3,
        unresolved_orders: 1,
        unresolved_fees: 1,
        source_gaps: false,
        maximum_path_loss: 3.0,
    };
    let mut second = first.clone();
    second.id = "b".into();
    second.block = "block2".into();
    second.start = 10.0;
    second.end = 30.0;
    second.start_mark_wealth = 1105.0;
    second.end_mark_wealth = 1107.0;
    second.start_close_wealth = 1103.0;
    second.end_close_wealth = 1107.0;
    second.external_net_inflow = 0.0;
    second.unresolved_orders = 0;
    second.unresolved_fees = 0;
    let report = evidence::report(&[first.clone(), second.clone()]).unwrap();
    assert_eq!(report.net_mark_change, 5.0);
    assert_eq!(report.net_executable_change, 6.0);
    assert_eq!(report.fees, 4.0);
    assert_eq!(report.waits, 14);
    assert!(!report.final_wealth_is_provisional);
    assert_eq!(report.block_rate_estimate.unwrap().mean, 5.0 / 30.0);
    second.start = 9.0;
    assert!(evidence::report(&[first, second]).is_err());
}
#[test]
fn observation_adapter_uses_normal_scope_and_does_not_double_use_batches() {
    use binance_mm::joint::bridge::{Adapter, Batch, ReferenceQuote};
    use binance_protocol::{
        Units,
        market::{AggTrade, Exact},
    };
    let units = Units {
        price_decimals: 0,
        quantity_decimals: 0,
        tick: 1,
        lot: 1,
    };
    let trade = |id, nq| AggTrade {
        symbol: "BTCUSDC".to_owned(),
        id,
        first_trade_id: id * 2,
        last_trade_id: id * 2 + 1,
        price: Exact {
            atoms: 99,
            scale: 0,
        },
        total_quantity: Exact { atoms: 5, scale: 0 },
        normal_quantity: nq,
        buyer_is_maker: true,
        event_ms: 9999,
        transaction_ms: 9998,
    };
    let mut batch = Batch {
        local_sequence: 1,
        received_at: 1.0,
        source_lower: 0.5,
        source_upper: 0.9,
        source: "ordinary-trades".into(),
        depth: vec![],
        ordinary_trades: vec![
            trade(1, Some(Exact { atoms: 1, scale: 0 })),
            trade(2, Some(Exact { atoms: 2, scale: 0 })),
        ],
        private: vec![],
        latency_features: vec![],
    };
    let mut adapter = Adapter::default();
    let o = adapter.convert(&batch, &units).unwrap();
    assert_eq!(o.trades.len(), 1);
    assert_eq!(o.trades[0].quantity, 3);
    let before = serde_json::to_vec(&adapter).unwrap();
    batch.local_sequence = 2;
    assert!(adapter.convert(&batch, &units).is_err());
    assert_eq!(serde_json::to_vec(&adapter).unwrap(), before);
    batch.ordinary_trades = vec![trade(3, None)];
    assert!(adapter.convert(&batch, &units).is_err());
    assert_eq!(serde_json::to_vec(&adapter).unwrap(), before);
    let mut reference = ReferenceQuote {
        base_usdt: 2000.0,
        usdt_per_usdc: 0.99,
        base_available: 9.0,
        fx_available: 9.2,
        maximum_age: 2.0,
        maximum_skew: 0.3,
    };
    assert!((reference.usdc(10.0).unwrap() - 2000.0 / 0.99).abs() < 1e-9);
    reference.fx_available = 11.0;
    assert!(reference.usdc(10.0).is_err());
}
#[test]
fn direct_block_ensemble_never_resamples_selection_into_fitting() {
    let mut r = request();
    assert!(direct::ensemble(&r, 2, 1, &budget()).is_err());
    let original: Vec<_> = r
        .episodes
        .iter()
        .filter(|e| e.start() < 50.0)
        .cloned()
        .collect();
    for mut e in original {
        e.id = format!("second-{}", e.id);
        e.time_block = "train-2".into();
        for s in &mut e.steps {
            s.state.time += 10.0;
        }
        e.final_state.time += 10.0;
        r.episodes.push(e);
    }
    let result = direct::ensemble(&r, 2, 7, &budget()).unwrap();
    assert_eq!(result.block_count, 2);
    assert_eq!(result.models.len(), 2);
    assert!(
        result
            .models
            .iter()
            .all(|f| f.model.training_end < r.training_cutoff
                && f.selection[0].validation.unsupported_rows == 0)
    );
}
#[test]
fn calibration_scores_zero_probability_keys_without_double_counting() {
    use std::collections::BTreeMap;
    let rows = vec![evidence::FillCalibrationRow {
        probabilities: BTreeMap::from([(0, 0.0), (1, 1.0)]),
        realized_lots: 0,
        predicted_loss_quantile: 1.0,
        realized_loss: 2.0,
    }];
    let result = evidence::calibrate(&rows, 1).unwrap();
    assert_eq!(result.multiclass_brier, 2.0);
    assert_eq!(result.unsupported_outcomes, 1);
    assert_eq!(result.tail_exceedance_rate, 1.0);
    let rows: Vec<_> = (0..2000)
        .map(|i| evidence::FillCalibrationRow {
            probabilities: BTreeMap::from([(0, 0.5), (1, 0.5)]),
            realized_lots: i % 2,
            predicted_loss_quantile: 1.0,
            realized_loss: 0.0,
        })
        .collect();
    let result = evidence::calibrate(&rows, 1).unwrap();
    assert_eq!(result.multiclass_brier, 0.5);
    assert!(result.randomized_pit_ks < 0.05);
}

#[test]
fn removed_strategy_dispatches_are_rejected() {
    for command in [
        "direct_workflow",
        "solve_direct",
        "solve",
        "infer",
        "adaptive_infer",
        "infer_snapshot",
        "fit_aggregated",
        "solve_core",
        "solve_connected",
        "compile_continuous_core",
    ] {
        let input = serde_json::json!({command: {}});
        assert!(serde_json::from_value::<binance_mm::joint::job::Job>(input).is_err());
    }
}

#[test]
fn observed_fit_cli_uses_received_events_and_exposure() {
    let job: binance_mm::joint::job::Job =
        serde_json::from_str(include_str!("../../../examples/fit-observed-local.json")).unwrap();
    let output = job.run().unwrap();
    let rate =
        output["model"]["modes"][0]["flows"][0]["observations"][0]["kernel"][0][0]["intercept"]
            .as_f64()
            .unwrap();
    assert!((rate - 4. / 2.5).abs() < 1e-4);
    assert_eq!(output["training_score"]["events"], 4);
    assert_eq!(output["training_score"]["intervals"], 5);
}
