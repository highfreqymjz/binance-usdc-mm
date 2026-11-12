use mm_sim::{
    experiment::{ExperimentConfig, run_experiment},
    scenarios::Scenario,
};
use std::time::SystemTime;

fn main() {
    let seed = 42;
    let scenarios = Scenario::all(seed);
    println!("=== Market Simulation & Validation Engine ===");
    println!("Scenarios: {}", scenarios.len());
    println!();

    let mut all_passed = true;
    for scenario in &scenarios {
        let config = ExperimentConfig {
            scenario: scenario.clone(),
            ..Default::default()
        };
        match run_experiment(&config) {
            Ok(output) => {
                let verdict = &output.verdict;
                println!(
                    "[{}] mean_net_increment={:.4} economic_effective={} qvi_dominates={}",
                    scenario.id,
                    output.policy_result.mean_net_increment,
                    verdict.economic_effective,
                    verdict
                        .layer2_baseline_delta
                        .as_ref()
                        .is_some_and(|c| c.qvi_dominates())
                );
                if !verdict.economic_effective {
                    all_passed = false;
                }
            }
            Err(e) => {
                println!("[{}] ERROR: {e}", scenario.id);
                all_passed = false;
            }
        }
    }

    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    println!();
    println!("Experiment completed at {} ns.", now);
    if all_passed {
        println!("All scenarios produced resolved wealth output.");
    } else {
        println!("Some scenarios did not establish economic effectiveness.");
    }
}
