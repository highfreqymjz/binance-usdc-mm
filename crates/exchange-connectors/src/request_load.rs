//! The request load a recovery policy puts on each venue rate-limit pool,
//! from the venues' documented per-endpoint costs, checked before an
//! execution service starts (`daemon::validate_execution_timing`).
//!
//! These are the venues' own limits, independent of the configured local
//! request budget (`core.requests`), which charges every read the same
//! `query` cost. Binance reports the used weight on every response
//! (`X-MBX-USED-WEIGHT-1M`, raised into the local budget by
//! `RequestBudget::observe`); Kraken does not, so its configured costs
//! must be right on their own.
//!
//! Sources, read 2026-11-12 (official documentation sites only):
//! - Binance USDⓈ-M futures, legacy docs under
//!   <https://developers.binance.com/legacy-docs/derivatives/usds-margined-futures/>:
//!   `market-data/rest-api/Exchange-Information` (`rateLimits`:
//!   REQUEST_WEIGHT 2400 per minute; the endpoint's weight 1),
//!   `account/rest-api/Account-Config` (5), `account/rest-api/Symbol-Config`
//!   (5), `account/rest-api/User-Commission-Rate` (20),
//!   `account/rest-api/Account-Information-V3` (5),
//!   `trade/rest-api/Position-Information-V3` (5),
//!   `trade/rest-api/Current-All-Open-Orders` (1 with a symbol),
//!   `trade/rest-api/All-Orders` (5), `trade/rest-api/Account-Trade-List`
//!   (5), `account/rest-api/Get-Income-History` (30),
//!   `market-data/rest-api/Mark-Price` (1 with a symbol),
//!   `trade/rest-api/Query-Order` (1),
//!   `trade/rest-api/Auto-Cancel-All-Open-Orders` (10).
//! - Kraken derivatives:
//!   <https://docs.kraken.com/exchange/guides/futures/ratelimits.md>:
//!   `/derivatives` endpoints 500 per 10 seconds (accounts 2,
//!   openpositions 2, openorders 2, orders/status 1, cancelallordersafter
//!   25; public endpoints cost nothing); `/history` endpoints a pool of up
//!   to 100 tokens refilled at 100 per 10 minutes (historicalorders 1,
//!   historicalexecutions 1, accountlog with count 51 to 1000: 3). The pool
//!   is counted here as at most 100 per any 10-minute window, which is
//!   stricter than the bucket.
//!
//! Each cycle is counted at its fewest reads: one history page per kind and
//! no order lookups. Further pages and lookups come on top, inside the
//! quarter of every pool the check leaves to orders, cancels and
//! connections; a cycle that runs out of budget waits and may be abandoned
//! (the account stays locked). Not verified against the live venues.
use crate::{Result, Venue, auto_recovery::Policy, execution::Binding};

/// A venue rate-limit pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pool {
    pub name: &'static str,
    pub capacity: u64,
    pub window_ms: u64,
}
pub const BINANCE_REQUEST_WEIGHT: Pool = Pool {
    name: "binance REQUEST_WEIGHT",
    capacity: 2400,
    window_ms: 60_000,
};
pub const KRAKEN_DERIVATIVES: Pool = Pool {
    name: "kraken /derivatives",
    capacity: 500,
    window_ms: 10_000,
};
pub const KRAKEN_HISTORY: Pool = Pool {
    name: "kraken /history",
    capacity: 100,
    window_ms: 600_000,
};
/// One documented read (or write) and its cost in one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub endpoint: &'static str,
    pub pool: Pool,
    pub cost: u64,
}
const fn binance(endpoint: &'static str, cost: u64) -> Read {
    Read {
        endpoint,
        pool: BINANCE_REQUEST_WEIGHT,
        cost,
    }
}
const fn kraken(endpoint: &'static str, cost: u64) -> Read {
    Read {
        endpoint,
        pool: KRAKEN_DERIVATIVES,
        cost,
    }
}
const fn kraken_history(endpoint: &'static str, cost: u64) -> Read {
    Read {
        endpoint,
        pool: KRAKEN_HISTORY,
        cost,
    }
}
/// What is counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// A light refresh (`auto_recovery::Refresh`).
    Light,
    /// A full recovery cycle (`auto_recovery::Recovery`) without the
    /// commission read.
    Full,
    /// Binance `GET /fapi/v1/commissionRate`, read by full cycles.
    Commission,
    /// One deadman renewal.
    Deadman,
}
const BINANCE_LIGHT: &[Read] = &[
    binance("GET /fapi/v3/account", 5),
    binance("GET /fapi/v3/positionRisk", 5),
    binance("GET /fapi/v1/openOrders (symbol)", 1),
    binance("GET /fapi/v1/premiumIndex (symbol)", 1),
];
const BINANCE_FULL: &[Read] = &[
    binance("GET /fapi/v1/exchangeInfo", 1),
    binance("GET /fapi/v1/accountConfig", 5),
    binance("GET /fapi/v1/symbolConfig", 5),
    binance("GET /fapi/v3/account (before)", 5),
    binance("GET /fapi/v3/positionRisk (before)", 5),
    binance("GET /fapi/v1/openOrders (symbol)", 1),
    binance("GET /fapi/v1/allOrders", 5),
    binance("GET /fapi/v1/userTrades", 5),
    binance("GET /fapi/v1/income", 30),
    binance("GET /fapi/v3/account (after)", 5),
    binance("GET /fapi/v3/positionRisk (after)", 5),
    binance("GET /fapi/v1/premiumIndex (symbol)", 1),
];
const BINANCE_COMMISSION: &[Read] = &[binance("GET /fapi/v1/commissionRate", 20)];
const BINANCE_DEADMAN: &[Read] = &[binance("POST /fapi/v1/countdownCancelAll", 10)];
const KRAKEN_LIGHT: &[Read] = &[
    kraken("GET accounts", 2),
    kraken("GET openpositions", 2),
    kraken("GET openorders", 2),
    kraken("GET tickers (public)", 0),
];
const KRAKEN_FULL: &[Read] = &[
    kraken("GET instruments (public)", 0),
    kraken("GET accounts (before)", 2),
    kraken("GET openpositions (before)", 2),
    kraken("GET openorders", 2),
    kraken_history("GET /api/history/v3/orders", 1),
    kraken_history("GET /api/history/v3/executions", 1),
    kraken_history("GET /api/history/v3/account-log (count 1000)", 3),
    kraken("GET accounts (after)", 2),
    kraken("GET openpositions (after)", 2),
    kraken("GET tickers (public)", 0),
];
const KRAKEN_DEADMAN: &[Read] = &[kraken("POST cancelallordersafter", 25)];
/// The documented reads of `work` on `venue`, at their fewest.
pub fn reads(venue: Venue, work: Work) -> &'static [Read] {
    match (venue, work) {
        (Venue::Binance, Work::Light) => BINANCE_LIGHT,
        (Venue::Binance, Work::Full) => BINANCE_FULL,
        (Venue::Binance, Work::Commission) => BINANCE_COMMISSION,
        (Venue::Binance, Work::Deadman) => BINANCE_DEADMAN,
        (Venue::Kraken, Work::Light) => KRAKEN_LIGHT,
        (Venue::Kraken, Work::Full) => KRAKEN_FULL,
        (Venue::Kraken, Work::Commission) => &[],
        (Venue::Kraken, Work::Deadman) => KRAKEN_DEADMAN,
    }
}
/// The pools a venue's recovery is charged to.
pub fn pools(venue: Venue) -> &'static [Pool] {
    match venue {
        Venue::Binance => &[BINANCE_REQUEST_WEIGHT],
        Venue::Kraken => &[KRAKEN_DERIVATIVES, KRAKEN_HISTORY],
    }
}
/// Cost of one `work` in `pool`.
pub fn cost(venue: Venue, work: Work, pool: Pool) -> u64 {
    reads(venue, work)
        .iter()
        .filter(|r| r.pool == pool)
        .map(|r| r.cost)
        .sum()
}
/// One pool's worst load in any of its windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Load {
    pub pool: Pool,
    /// (what, how many in one window, cost of each).
    pub parts: Vec<(Work, u64, u64)>,
    pub total: u64,
}
impl Load {
    /// Three quarters of the pool: the rest is left to orders, cancels,
    /// connections, further history pages and order lookups.
    pub fn allowed(&self) -> u64 {
        self.pool.capacity / 4 * 3
    }
    pub fn describe(&self) -> String {
        let parts: Vec<String> = self
            .parts
            .iter()
            .filter(|(_, n, c)| n * c > 0)
            .map(|(work, n, c)| format!("{n} {work:?} × {c} = {}", n * c))
            .collect();
        format!(
            "{} ({} per {} ms): {} = {}, allowed {}",
            self.pool.name,
            self.pool.capacity,
            self.pool.window_ms,
            parts.join(" + "),
            self.total,
            self.allowed()
        )
    }
}
/// How many of something started at most once per `period_ms` fit in one
/// `window_ms`.
fn per_window(window_ms: u64, period_ms: u64) -> u64 {
    (window_ms / period_ms.max(1)).saturating_add(1)
}
/// The worst load of `policy` and deadman renewals every
/// `renewal_interval_ms` in each venue pool. Without light refreshes every
/// cycle is a full one (with the commission read, when bound) once per
/// `refresh_ms`. With them: a light refresh once per `refresh_ms`, a full
/// cycle once per `full_spacing_ms` and a commission read once per
/// `commission_refresh_ms`.
pub fn loads(binding: &Binding, policy: &Policy, renewal_interval_ms: u64) -> Vec<Load> {
    let venue = binding.venue;
    let commission = crate::auto_recovery::reads_commission(binding);
    pools(venue)
        .iter()
        .map(|&pool| {
            let window = pool.window_ms;
            let mut parts = Vec::new();
            match &policy.light {
                None => {
                    let cycles = per_window(window, policy.refresh_ms);
                    parts.push((Work::Full, cycles, cost(venue, Work::Full, pool)));
                    if commission {
                        parts.push((
                            Work::Commission,
                            cycles,
                            cost(venue, Work::Commission, pool),
                        ));
                    }
                }
                Some(light) => {
                    parts.push((
                        Work::Light,
                        per_window(window, policy.refresh_ms),
                        cost(venue, Work::Light, pool),
                    ));
                    parts.push((
                        Work::Full,
                        per_window(window, light.full_spacing_ms),
                        cost(venue, Work::Full, pool),
                    ));
                    if commission {
                        parts.push((
                            Work::Commission,
                            per_window(window, light.commission_refresh_ms),
                            cost(venue, Work::Commission, pool),
                        ));
                    }
                }
            }
            parts.push((
                Work::Deadman,
                per_window(window, renewal_interval_ms),
                cost(venue, Work::Deadman, pool),
            ));
            let total = parts
                .iter()
                .map(|(_, n, c)| n.saturating_mul(*c))
                .fold(0u64, u64::saturating_add);
            Load { pool, parts, total }
        })
        .collect()
}
/// Refuses a recovery policy whose documented load is above three quarters
/// of any venue pool, naming the numbers.
pub fn check(binding: &Binding, policy: &Policy, renewal_interval_ms: u64) -> Result<()> {
    for load in loads(binding, policy, renewal_interval_ms) {
        if load.total > load.allowed() {
            return Err(format!(
                "execution.recovery against the venue's documented request costs: {}; \
                 lengthen recovery.refresh_ms or configure recovery.light with a longer \
                 full_spacing_ms",
                load.describe()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_recovery::LightPolicy;

    fn binding(venue: &str, fees: bool) -> Binding {
        let raw = match venue {
            "binance" => include_str!("../../../examples/binance-service.json"),
            _ => include_str!("../../../archive/kraken/examples/kraken-service.json"),
        };
        let v: serde_json::Value = serde_json::from_str(raw).unwrap();
        let mut binding: Binding = serde_json::from_value(v["binding"].clone()).unwrap();
        if !fees {
            binding.contract.fee_schedule = None;
        } else {
            assert!(binding.contract.fee_schedule.is_some());
        }
        binding
    }
    fn policy(refresh_ms: u64, light: Option<LightPolicy>) -> Policy {
        Policy {
            inception_ms: 0,
            retained_since_ms: 0,
            maximum_pages: 10,
            refresh_ms,
            health_ttl_ms: 5_000,
            maximum_cycle_ms: 1_400,
            light,
        }
    }

    /// The documented per-cycle costs, summed from the table.
    #[test]
    fn cycle_costs_add_up_from_the_documented_endpoint_weights() {
        let w = BINANCE_REQUEST_WEIGHT;
        assert_eq!(cost(Venue::Binance, Work::Light, w), 12);
        assert_eq!(cost(Venue::Binance, Work::Full, w), 73);
        assert_eq!(cost(Venue::Binance, Work::Commission, w), 20);
        assert_eq!(cost(Venue::Binance, Work::Deadman, w), 10);
        assert_eq!(cost(Venue::Kraken, Work::Light, KRAKEN_DERIVATIVES), 6);
        assert_eq!(cost(Venue::Kraken, Work::Full, KRAKEN_DERIVATIVES), 10);
        assert_eq!(cost(Venue::Kraken, Work::Full, KRAKEN_HISTORY), 5);
        assert_eq!(cost(Venue::Kraken, Work::Light, KRAKEN_HISTORY), 0);
        assert_eq!(cost(Venue::Kraken, Work::Deadman, KRAKEN_DERIVATIVES), 25);
        // The reads a cycle sends, as `auto_recovery` counts them.
        let b = binding("binance", true);
        assert_eq!(
            reads(Venue::Binance, Work::Full).len() as u64,
            crate::auto_recovery::full_queries_without_commission(&b)
        );
        assert_eq!(
            reads(Venue::Binance, Work::Light).len() as u64,
            crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH
        );
        assert_eq!(
            reads(Venue::Kraken, Work::Light).len() as u64,
            crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH
        );
        assert_eq!(
            reads(Venue::Kraken, Work::Full).len() as u64,
            crate::auto_recovery::full_queries_without_commission(&binding("kraken", false))
        );
    }

    /// The previous configuration (a full cycle every 400 ms, every 1000 ms)
    /// does not fit either venue; the numbers are named.
    #[test]
    fn full_cycles_every_refresh_are_refused_with_the_numbers() {
        let b = binding("binance", true);
        // 151 × (73 + 20) + 20 × 10 = 14243 against 1800.
        let error = check(&b, &policy(400, None), 3_100).unwrap_err();
        assert!(
            error.contains("binance REQUEST_WEIGHT (2400 per 60000 ms)"),
            "{error}"
        );
        assert!(error.contains("151 Full × 73 = 11023"), "{error}");
        assert!(error.contains("151 Commission × 20 = 3020"), "{error}");
        assert!(error.contains("= 14243, allowed 1800"), "{error}");
        let error = check(&b, &policy(1_000, None), 3_100).unwrap_err();
        assert!(error.contains("61 Full × 73"), "{error}");
        // Kraken: the derivatives pool fits, the history pool does not.
        let k = binding("kraken", false);
        let loads = loads(&k, &policy(400, None), 3_100);
        assert_eq!(loads[0].total, 26 * 10 + 4 * 25);
        assert!(loads[0].total <= loads[0].allowed());
        assert_eq!(loads[1].total, 1_501 * 5);
        let error = check(&k, &policy(400, None), 3_100).unwrap_err();
        assert!(
            error.contains("kraken /history (100 per 600000 ms)"),
            "{error}"
        );
        assert!(error.contains("allowed 75"), "{error}");
    }

    /// Light refreshes between spaced full cycles fit, at the margins the
    /// examples use; one step closer and they are refused.
    #[test]
    fn light_refreshes_with_spaced_full_cycles_fit_and_the_margin_is_tight() {
        let b = binding("binance", true);
        let light = |spacing: u64| {
            Some(LightPolicy {
                full_refresh_ms: 30_000,
                full_spacing_ms: spacing,
                full_valid_ms: 40_000,
                commission_refresh_ms: 600_000,
            })
        };
        // 61 × 12 + 11 × 73 + 1 × 20 + 20 × 10 = 1755.
        let load = &loads(&b, &policy(1_000, light(6_000)), 3_100)[0];
        assert_eq!(load.total, 1_755, "{}", load.describe());
        assert!(check(&b, &policy(1_000, light(6_000)), 3_100).is_ok());
        // 13 full cycles a minute: 1901.
        let error = check(&b, &policy(1_000, light(5_000)), 3_100).unwrap_err();
        assert!(error.contains("13 Full × 73"), "{error}");
        let k = binding("kraken", false);
        // History: 600000 / 45000 + 1 = 14 full cycles × 5 = 70 of 75.
        assert!(check(&k, &policy(400, light(45_000)), 3_100).is_ok());
        let error = check(&k, &policy(400, light(40_000)), 3_100).unwrap_err();
        assert!(error.contains("16 Full × 5 = 80"), "{error}");
    }
}
