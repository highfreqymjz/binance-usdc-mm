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
    use crate::release_template::{self, tests as template};
    let mut input = template::input(lots);
    input.contract = config.contract.clone();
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
