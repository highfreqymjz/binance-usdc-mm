//! A synthetic model release that posts (test builds only): the two-sided
//! quote-edge release of `release_template` with synthetic fitted numbers
//! and a test-only favourable adverse selection. It is not a calibrated
//! model and no decision it makes means anything about a market: it only
//! lets the service send a quote through its real admission path. Not
//! verified against the live venue.
use crate::observation_bridge::ModelRelease;
use mm_core::engine::Config;
use mm_core::joint::controller::fingerprint;
use std::collections::BTreeMap;

/// A test-only error budget: every term declared as `money`, with a
/// description that says so. Not an estimate of anything.
pub(crate) fn test_only_error_budget(money: f64) -> mm_core::joint::qvi::ErrorBudget {
    let term = || {
        Some(mm_core::joint::qvi::ErrorTerm {
            money,
            source: mm_core::joint::qvi::ErrorSource::Declared {
                evidence_sha256: fingerprint(&"test-only synthetic error budget").unwrap(),
                description: "test-only: declared for a synthetic venue-double release".into(),
            },
        })
    };
    mm_core::joint::qvi::ErrorBudget {
        interpolation: term(),
        time_discretization: term(),
        state_truncation: term(),
        action_restriction: term(),
        belief_compression: term(),
        statistical: term(),
        structural: term(),
        event_tail: term(),
        online_step: term(),
    }
}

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
pub(crate) fn posting(config: &Config, _side: i8, _price: i64, lots: i64) -> ModelRelease {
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
    fitted.exit_ticks = 0.0;
    fitted.mark_drift_bound = 0.0;
    let built = release_template::program(&input, &fitted).unwrap();
    let release = template::with_adverse(built, 5.0).build().unwrap();
    release.validate().unwrap();
    release
}
