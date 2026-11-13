//! The offline runner's command line: costs that change J are required
//! inputs and are printed with the results.

use std::process::Command;

fn mm_sim(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mm-sim"))
        .args(args)
        .output()
        .expect("run mm-sim")
}

/// J = W_resolved - W_start - operating cost: the operating cost is an
/// input like the taker fee, never a silent zero, and the output states it.
#[test]
fn operating_cost_is_a_required_input_and_is_printed() {
    let out = mm_sim(&["4000", "250", "2", "1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("operating cost 250 atoms/s"),
        "the operating cost is not stated: {stdout}"
    );
    // The queue-law sensitivity range is part of the output.
    assert!(stdout.contains("cancellation-law sensitivity"), "{stdout}");
    assert!(
        stdout.contains("adversarial        fixed spread"),
        "{stdout}"
    );
    let missing = mm_sim(&["4000"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("operating-cost"));
    let negative = mm_sim(&["4000", "-1", "2", "1"]);
    assert_eq!(negative.status.code(), Some(2));
}
