use binance_mm::joint::smdp::{Action, Branch, Node, Problem};
fn branch(p: f64, next: usize, reward: f64, hit: bool) -> Branch {
    Branch {
        probability: p,
        next,
        observation: "timer".into(),
        reward_usdc: reward,
        risk_hit: hit,
    }
}
fn problem() -> Problem {
    Problem {
        horizon_ns: 10,
        nodes: vec![
            Node {
                time_ns: 0,
                terminal_usdc: None,
                actions: vec![
                    Action {
                        id: "wait".into(),
                        branches: vec![branch(1.0, 2, 0.0, false)],
                    },
                    Action {
                        id: "post".into(),
                        branches: vec![branch(0.5, 1, 2.0, true), branch(0.5, 1, 0.0, false)],
                    },
                ],
            },
            Node {
                time_ns: 5,
                terminal_usdc: None,
                actions: vec![Action {
                    id: "resolve".into(),
                    branches: vec![branch(1.0, 2, -0.25, false)],
                }],
            },
            Node {
                time_ns: 10,
                terminal_usdc: Some(-0.1),
                actions: vec![],
            },
        ],
    }
}
#[test]
fn physical_horizon_integrates_hidden_rewards_and_crossings() {
    let s = problem().solve().unwrap();
    assert_eq!(s.action[0].as_deref(), Some("post"));
    assert!((s.value_usdc[0] - 0.65).abs() < 1e-12);
    assert_eq!(s.path_hit_probability_upper_bound[0], 0.5);
}
#[test]
fn identical_observation_cannot_reveal_hidden_path() {
    let mut p = problem();
    p.nodes.push(p.nodes[1].clone());
    p.nodes[0].actions[1].branches[1].next = 3;
    assert!(p.solve().is_err());
}
#[test]
fn rejects_zeno_unresolved_horizon_and_missing_probability() {
    let mut p = problem();
    p.nodes[1].time_ns = 0;
    assert!(p.solve().is_err());
    let mut p = problem();
    p.nodes[2].terminal_usdc = None;
    assert!(p.solve().is_err());
    let mut p = problem();
    p.nodes[0].actions[1].branches.pop();
    assert!(p.solve().is_err());
}

#[test]
fn shared_policy_does_not_reoptimize_for_each_model() {
    let p = problem();
    let policy = vec![Some("wait".into()), Some("resolve".into()), None];
    let value = p.evaluate_policy(&policy).unwrap();
    assert_eq!(value.value_usdc[0], -0.1);
    assert_eq!(value.path_hit_probability_upper_bound[0], 0.0);
    assert!(p.evaluate_policy(&[]).is_err());
    let mut invalid = policy;
    invalid[0] = Some("unsupported".into());
    assert!(p.evaluate_policy(&invalid).is_err());
}

#[test]
fn session_risk_budget_controls_complete_policy_mixture() {
    let p = problem();
    let safe = p.solve_constrained(0, 0.0, 100).unwrap();
    assert_eq!(safe.value_usdc, -0.1);
    let mixed = p.solve_constrained(0, 0.25, 100).unwrap();
    assert!((mixed.value_usdc - 0.275).abs() < 1e-12);
    assert!(mixed.path_hit_upper_bound <= 0.25);
    assert_eq!(mixed.policies.len(), 2);
    assert!(p.solve_constrained(0, 0.25, 1).is_err());
    assert!(p.solve_constrained(0, f64::NAN, 100).is_err());
}
