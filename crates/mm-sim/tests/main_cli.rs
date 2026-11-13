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

/// The quoting part is the gross spread against the mid before each fill,
/// positive by construction for passive fills: the output never tests it
/// or points the reader to it. What is tested is the reference policy's
/// net after the calibrated drift, alone and against the fixed spread.
#[test]
fn the_quoting_part_is_not_read_as_profit() {
    let out = mm_sim(&["4000", "0", "2", "1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(!stdout.contains("read its quoting part"), "{stdout}");
    let split: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("reference P&L = quoting"))
        .collect();
    assert_eq!(split.len(), 17, "{stdout}");
    for l in &split {
        let quoting = l.split(" + directional").next().unwrap();
        assert!(!quoting.contains("rejects"), "{l}");
        assert!(quoting.contains("positive by construction"), "{l}");
        assert!(l.contains("calibrated drift"), "{l}");
    }
    let after = stdout
        .lines()
        .filter(|l| l.contains("reference net after the calibrated drift"))
        .count();
    assert_eq!(after, 17, "{stdout}");
    let leads = stdout
        .lines()
        .filter(|l| l.contains("reference - fixed spread after each one's calibrated drift"))
        .count();
    assert_eq!(leads, 17, "{stdout}");
}
