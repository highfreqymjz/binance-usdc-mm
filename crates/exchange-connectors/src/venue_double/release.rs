//! A synthetic model release that posts (test builds only): the two-sided
//! quote-edge release of `release_template` with synthetic fitted numbers
//! and a test-only favourable adverse selection. It is not a calibrated
//! model and no decision it makes means anything about a market: it only
//! lets the service send a quote through its real admission path. Not
//! verified against the live venue.
use crate::observation_bridge::ModelRelease;
use mm_core::engine::Config;
use std::collections::BTreeMap;

/// Batch signatures of the double's frames. Market and account batches
/// carry the example's one observation label; health, request counters
/// and deadman facts are deterministic side evidence.
const MARKET_BATCHES: &[&str] = &[
    "book_snapshot",
    "book_delta",
    "ticker",
    "trade",
    "mark",
    "reference",
    "mark+reference",
    "receipt",
    "fill",
    "fill+receipt",
    "cash",
    "cash+fill+receipt",
];
const SIDE_EVIDENCE: &[&str] = &["", "health"];

/// A two-sided quote-edge release for the core `config`
/// (`release_template::program`, synthetic fitted numbers, a test-only
/// favourable adverse selection naming the estimate `"a" * 64`), so the
/// service quotes through its real admission path. `side` and `price` are
/// not used: the release posts at the touch of whichever side it decides.
/// The core's fee gate must name the same estimate. Not a calibrated model;
/// not verified against the live venue.
///
/// The build solves the release and every error re-solve (minutes in a
/// release build, far longer in a debug one), so it is built once per
/// (contract, lots) in a test process and cloned: every end-to-end run of the
/// same contract gets the same release.
pub(crate) fn posting(config: &Config, _side: i8, _price: i64, lots: i64) -> ModelRelease {
    use std::sync::{Arc, Mutex, OnceLock};
    type Cache = Mutex<BTreeMap<String, Arc<OnceLock<ModelRelease>>>>;
    static BUILT: OnceLock<Cache> = OnceLock::new();
    let key = format!(
        "{}/{lots}",
        serde_json::to_string(&config.contract).expect("contract serializes")
    );
    let slot = BUILT
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .clone();
    slot.get_or_init(|| build_posting(config, lots)).clone()
}

fn build_posting(config: &Config, lots: i64) -> ModelRelease {
    build_posting_for(&config.contract, lots)
}

fn build_posting_for(contract: &mm_core::contracts::Contract, lots: i64) -> ModelRelease {
    use crate::release_template::{self, tests as template};
    let mut input = template::input(lots);
    input.contract = contract.clone();
    input.batch_labels = MARKET_BATCHES
        .iter()
        .map(|s| ((*s).to_owned(), Some(release_template::MARKET.to_owned())))
        .chain(SIDE_EVIDENCE.iter().map(|s| ((*s).to_owned(), None)))
        .chain(
            ["fill", "receipt", "fill+receipt"]
                .iter()
                .map(|s| ((*s).to_owned(), Some(release_template::PRIVATE.to_owned()))),
        )
        .collect::<BTreeMap<_, _>>();
    let mut fitted = template::fitted(0.5);
    for e in &mut fitted.empty_edge {
        e.theta = 1.5;
    }
    for c in &mut fitted.close_ticks {
        c.ticks_per_lot = 0.0;
    }
    fitted.mark_drift_bound = 0.0;
    // Test-only, so that the gate can admit a post on this tiny mesh: the
    // fill intensity does not decay with the edge and the edges and mark
    // barely move, so the value is nearly linear on the three-point edge
    // axes and the interpolation term stays below the posting advantage;
    // the 0.4 s horizon's doubling error (of the order of the value
    // itself) is declared tiny, as in the simulated-venue end-to-end test.
    for law in fitted.fill.iter_mut().flat_map(|f| f.laws.iter_mut()) {
        law.decay_per_tick = 0.0;
        law.join_edge = 1.5;
    }
    for edge in &mut fitted.empty_edge {
        edge.variance = 1e-6;
    }
    fitted.mark.variance = 1e-6;
    input.errors.event_tail = serde_json::from_value(serde_json::json!({
        "money": 1e-9, "evidence_sha256": "e".repeat(64),
        "description": "test-only: synthetic posting release"}))
    .unwrap();
    let mut built = release_template::program(&input, &fitted).unwrap();
    // Test-only, like the zero close cost: no fill before the closing
    // cancel's confirmation, so that posting is worth more than waiting.
    if let Some(a) = built.build.program.edge_accounting.as_mut() {
        a.pending.fill_rate_per_second = 0.0;
    }
    let release = template::with_adverse(built, 5.0).build().unwrap();
    release.validate().unwrap();
    release
}

#[cfg(test)]
mod tests {
    use mm_core::joint::qvi::Choice;

    // The posting release's gate can admit new risk: the no-new-risk value
    // W and the gated value U carry known budgets (B_W, B_U), the gate bound
    // B_V + B_W exists, and at the release's decision time some state's
    // advantage of posting over W is beyond that bound and decide posts
    // there. Synthetic numbers (a test-only favourable edge and adverse
    // selection); says nothing about a market.
    #[test]
    fn the_posting_release_knows_every_gate_budget_and_posts_where_the_advantage_is_large() {
        let release = super::build_posting_for(&crate::release_template::tests::contract(), 1);
        let artifact = &release.artifact;
        let restricted = artifact
            .restricted_value
            .as_ref()
            .expect("no-new-risk value");
        assert!(
            restricted.error.total().is_some(),
            "B_W unknown: {:?}",
            restricted.error.unknown_terms()
        );
        let gated = artifact
            .gated_value
            .as_ref()
            .expect("gated value (bound B_V + B_W)");
        assert!(
            gated.value.error.total().is_some(),
            "B_U unknown: {:?}",
            gated.value.error.unknown_terms()
        );
        let bound = artifact.value.error.total().unwrap() + restricted.error.total().unwrap();
        assert_eq!(gated.admission_bound, bound);
        let time = artifact.value.slices.last().unwrap().time;
        let mut posts = 0;
        let mut examined = 0;
        for state in artifact.value.domain.nodes().unwrap() {
            let risk = |id: &str| artifact.adds_risk_offline(state.mode, id);
            let gate = artifact.gate(&risk);
            let decision = match artifact.value.decide(
                &artifact.model,
                time,
                &state,
                artifact.maximum_review_seconds,
                &gate,
            ) {
                Ok(decision) => decision,
                Err(error) if error.contains("value support") => continue,
                Err(error) => panic!("{error}"),
            };
            examined += 1;
            let (Choice::Wait(id) | Choice::Intervene(id)) = &decision.choice else {
                continue;
            };
            if artifact.adds_risk_offline(state.mode, id).unwrap() {
                let advantage = decision.advantage.expect("a post has an advantage over W");
                let epsilon = decision.epsilon_a.expect("a post has a known gate bound");
                assert!(advantage - epsilon > 0.0, "{decision:?}");
                posts += 1;
            }
        }
        println!(
            "posting release: {posts} of {examined} states post at t = {time}, gate bound {bound:e}"
        );
        assert!(
            posts > 0,
            "the gate never admits a post ({examined} states)"
        );
    }
}
