// TEMPORARY perf probe (not committed).
use crate::release_template::{self, tests as template};
fn build(lots: &[i64]) {
    build_with(lots, false)
}
fn build_with(lots: &[i64], perturbed: bool) {
    let mut input = template::input(lots[0]);
    if perturbed {
        input.numerical.end = 0.2;
        input.errors.statistical = serde_json::from_value(serde_json::json!({"perturbation": {
            "z": 2.0, "fill_rate_relative_se": 0.1,
            "drift_mean_se_ticks": [[release_template::BID_EDGE, 0.05], [release_template::ASK_EDGE, 0.05]],
            "evidence_sha256": "e".repeat(64), "description": "test-only"}})).unwrap();
    }
    input.order_lots = lots.to_vec();
    let top = *lots.iter().max().unwrap();
    input.maximum_inventory_lots = top;
    input.support.maximum_order_lots = top;
    input.support.maximum_inventory_lots = top;
    let built = release_template::program(&input, &template::fitted(0.5)).unwrap();
    let t = std::time::Instant::now();
    let release = template::with_adverse(built, -1.0).build().unwrap();
    eprintln!("PROF total_build lots={lots:?} {:.3}", t.elapsed().as_secs_f64());
    release.validate().unwrap();
    if let Ok(dir) = std::env::var("MM_DUMP") {
        let a = &release.artifact;
        let j = serde_json::json!({"value": a.value, "restricted": a.restricted_value,
            "gated": a.gated_value.as_ref().map(|g| (&g.value, g.admission_bound))});
        std::fs::write(format!("{dir}/dump-{}{}.json", lots.len()*10+lots[0] as usize, if perturbed {"p"} else {""}), serde_json::to_vec(&j).unwrap()).unwrap();
    }
}
#[test] #[ignore] fn probe_one_lot() { build(&[1]) }
#[test] #[ignore] fn probe_two_lots() { build(&[2]) }
#[test] #[ignore] fn probe_two_sizes() { build(&[1, 2]) }
#[test]
#[ignore]
fn probe_dump_fixture() {
    let mut input = template::input(1);
    input.numerical.end = 0.2;
    let built = release_template::program(&input, &template::fitted(0.5)).unwrap();
    let build = template::with_adverse(built, -1.0);
    let path = std::env::var("MM_FIXTURE").unwrap();
    std::fs::write(&path, serde_json::to_vec_pretty(&build).unwrap()).unwrap();
    let t = std::time::Instant::now();
    build.build().unwrap();
    eprintln!("PROF fixture build {:.3}", t.elapsed().as_secs_f64());
}
#[test] #[ignore] fn probe_perturbed() { build_with(&[1], true) }
#[test]
#[ignore]
fn probe_single_solve_scaling() {
    use mm_core::joint::qvi;
    let built = release_template::program(&template::input(1), &template::fitted(0.5)).unwrap();
    let program = &template::with_adverse(built, -1.0).program;
    let mut wide = program.domain.clone();
    wide.maximum_nodes = 10_000_000;
    for a in 0..wide.axes.len() {
        wide.axes[a] = mm_core::joint::compile::widened_axis(&wide.axes[a]);
    }
    let model = program.model_on(&wide).unwrap();
    for threads in [1, 4, 8, 16] {
        qvi::set_solver_threads(threads);
        let t = std::time::Instant::now();
        let v = qvi::solve_values(&model, &wide, &program.numerical, None).unwrap();
        eprintln!("SCALE threads {threads} slices {} secs {:.2}", v.slices.len(), t.elapsed().as_secs_f64());
    }
}
