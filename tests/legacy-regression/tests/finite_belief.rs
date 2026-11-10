use binance_mm::joint::observable::{FiniteModel, HiddenAction, Outcome};
fn outcome(next: usize, obs: &str, reward: f64) -> Outcome {
    Outcome {
        next_hidden: next,
        observation: obs.into(),
        probability: 1.0,
        reward_usdc: reward,
        risk_hit: false,
    }
}
fn model(reveal: bool) -> FiniteModel {
    FiniteModel {
        times_ns: vec![0, 5, 10],
        prior: vec![0.5, 0.5],
        terminal_usdc: vec![0.0, 0.0],
        maximum_nodes: 100,
        maximum_branches: 100,
        intervals: vec![
            vec![HiddenAction {
                id: "wait".into(),
                rows: vec![
                    vec![outcome(0, "timer", 10.0)],
                    vec![outcome(1, if reveal { "signal" } else { "timer" }, -10.0)],
                ],
            }],
            vec![
                HiddenAction {
                    id: "buy".into(),
                    rows: vec![vec![outcome(0, "end", 1.0)], vec![outcome(1, "end", -1.0)]],
                },
                HiddenAction {
                    id: "sell".into(),
                    rows: vec![vec![outcome(0, "end", -1.0)], vec![outcome(1, "end", 1.0)]],
                },
            ],
        ],
    }
}
#[test]
fn hidden_reward_does_not_reveal_state_but_received_signal_does() {
    let hidden = model(false).compile().unwrap();
    assert_eq!(
        hidden.nodes[0].actions[0].branches[0].next,
        hidden.nodes[0].actions[0].branches[1].next
    );
    assert!(hidden.solve().unwrap().value_usdc[0].abs() < 1e-12);
    assert!((model(true).compile().unwrap().solve().unwrap().value_usdc[0] - 1.0).abs() < 1e-12);
}
#[test]
fn capacity_and_invalid_kernel_fail_without_partial_solution() {
    let mut m = model(false);
    m.maximum_nodes = 1;
    assert!(m.compile().is_err());
    let mut m = model(false);
    m.maximum_branches = 1;
    assert!(m.compile().is_err());
    let mut m = model(false);
    m.intervals[0][0].rows[0][0].probability = 0.5;
    assert!(m.compile().is_err());
    let mut m = model(false);
    m.prior[0] = f64::NAN;
    assert!(m.compile().is_err());
}
#[test]
fn removed_duplicate_job_is_rejected() {
    assert!(
        serde_json::from_str::<binance_mm::joint::job::Job>(r#"{"adaptive_solve":{}}"#).is_err()
    );
}
