//! The release build's numbers do not depend on how the solver is run.
//!
//! A release of the synthetic example program is built and every number
//! the build produces is hashed bit for bit: the value V̂, the no-new-risk
//! value Ŵ and the gated value Û (every slice's values, support and
//! policy) and every error term of their budgets, and compared with digests
//! recorded with the solver before the speed work (one evaluation of each
//! node's generator per step, the stencil cache, the parallel re-solves and
//! threads) or, where a correction changed the numbers, after it (see
//! `BEFORE`); the same bits come out single-threaded and
//! multi-threaded. Synthetic example model only; nothing here is evidence
//! about a market.
use mm_core::{
    contracts::ReleaseBuild,
    joint::qvi::{self, ValueFunction},
};

/// The example release build, its posterior mesh refined to `cells`
/// cells and its horizon set to `end` seconds.
fn example(cells: usize, end: f64) -> ReleaseBuild {
    let mut json: serde_json::Value = serde_json::from_str(include_str!(
        "../../../archive/kraken/examples/release-build-kraken.json"
    ))
    .unwrap();
    let program = &mut json["program"];
    program["domain"]["axes"] = serde_json::json!([(0..=cells)
        .map(|k| k as f64 / cells as f64)
        .collect::<Vec<_>>()]);
    program["domain"]["maximum_nodes"] = serde_json::json!(100_000);
    program["numerical"]["end"] = serde_json::json!(end);
    serde_json::from_value(json).unwrap()
}

fn feed(hash: &mut sha2::Sha256, value: &ValueFunction) {
    use sha2::Digest;
    hash.update(value.model_version.as_bytes());
    for slice in &value.slices {
        hash.update(slice.time.to_bits().to_le_bytes());
        for v in &slice.value {
            hash.update(v.to_bits().to_le_bytes());
        }
        for s in &slice.supported {
            hash.update([u8::from(*s)]);
        }
        for p in &slice.policy {
            hash.update(serde_json::to_vec(p).unwrap());
        }
    }
    for (name, term) in value.error.terms() {
        hash.update(name.as_bytes());
        if let Some(term) = term {
            hash.update(term.money.to_bits().to_le_bytes());
        }
    }
}

fn digest(build: ReleaseBuild) -> String {
    use sha2::Digest;
    let release = build.build().unwrap();
    let artifact = &release.artifact;
    let mut hash = sha2::Sha256::new();
    feed(&mut hash, &artifact.value);
    if let Some(restricted) = &artifact.restricted_value {
        feed(&mut hash, restricted);
    }
    if let Some(gated) = &artifact.gated_value {
        hash.update(gated.admission_bound.to_bits().to_le_bytes());
        feed(&mut hash, &gated.value);
    }
    format!("{:x}", hash.finalize())
}

/// (posterior cells, horizon seconds, digest). The first two were recorded
/// with the solver before the speed work (integration d550f9a) and are
/// unchanged by it. The 300-cell mesh is large enough for the solver to
/// split its nodes across threads; its digest is the corrected solver's: on
/// it 20 grid steps fail the CFL test by rounding of their own length and
/// are split into substeps, which the old solver started each from the
/// interval's first values instead of the previous substep's (digest
/// e4e5d7c7… before the correction).
const BEFORE: [(usize, f64, &str); 3] = [
    (
        2,
        0.05,
        "a68782fce3bf7897361e4806cd77fde5ad470f4a1f6dc8bf50a1b0110127c940",
    ),
    (
        16,
        0.3,
        "635d4b81a1c0df739a940f046bcfe7e7deea1c089cd2ef2ac588187a24d5d4f0",
    ),
    (
        300,
        0.05,
        "2aeeb2c7bb0d68d74262318531686938ea3bec4ba61027fee72c695f3cd87b0c",
    ),
];

#[test]
fn the_release_numbers_are_bit_identical_to_the_unoptimized_solver_at_any_thread_count() {
    // The thread count is process-wide; the other tests of this binary do
    // not depend on it (results never do, only the speed).
    for threads in [1, 8, 0] {
        qvi::set_solver_threads(threads);
        for (cells, end, before) in BEFORE {
            assert_eq!(
                digest(example(cells, end)),
                before,
                "{cells} cells, {end} s, {threads} threads (0: default)"
            );
        }
    }
    qvi::set_solver_threads(0);
}
