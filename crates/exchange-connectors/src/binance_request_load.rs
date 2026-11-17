//! Binance USD-M request load for a recovery policy, checked before an
//! execution service starts (`daemon::validate_execution_timing`). These are
//! the exchange's documented endpoint costs, independent of the configured local
//! request budget (`core.requests`). Capacities and windows are accepted only
//! from current exchangeInfo rateLimits, never from documentation examples.
//! Binance reports the used weight on every response
//! (`X-MBX-USED-WEIGHT-1M`, raised into the local budget by
//! `RequestBudget::observe`).
//!
//! Endpoint contract sources (documented, live endpoint verification remains required):
//! - Binance USDⓈ-M futures REST catalog:
//!   <https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/account>,
//!   <https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade>,
//!   <https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data>:
//!   `market-data/rest-api/Exchange-Information` (`rateLimits`:
//!   current REQUEST_WEIGHT / ORDERS windows; the endpoint's weight 1),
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
//!
//! Each cycle is counted at its fewest reads: one history page per kind and
//! no order lookups. Further pages and lookups come on top, inside the
//! quarter of the pool share the check leaves to orders, cancels and
//! connections; a cycle that runs out of budget waits and may be abandoned
//! (the account stays locked). Not verified against the live Binance endpoint.
use crate::{Result, auto_recovery::Policy, execution::Binding};
use mm_core::request_budget::{Limit, ManagedRequests};
use serde::Deserialize;
use std::collections::BTreeMap;

/// A Binance USD-M request-weight pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pool {
    pub name: &'static str,
    pub capacity: u64,
    pub window_ms: u64,
}
/// One documented read (or write) and its REQUEST_WEIGHT cost. Each read
/// consumes this cost in every current request-weight window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub endpoint: &'static str,
    pub cost: u64,
}
const fn binance(endpoint: &'static str, cost: u64) -> Read {
    Read { endpoint, cost }
}

/// Parse authoritative limits, retaining the same dimensions as Binance's
/// response counters. Unknown types/intervals cannot silently escape tracking.
pub fn parse_limits(raw: &[u8]) -> Result<BTreeMap<String, Limit>> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(rename = "rateLimits")]
        rate_limits: Vec<Row>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        rate_limit_type: String,
        interval: String,
        interval_num: u64,
        limit: u64,
    }
    let response: Response =
        serde_json::from_slice(raw).map_err(|e| format!("invalid exchangeInfo rateLimits: {e}"))?;
    if response.rate_limits.is_empty() || response.rate_limits.len() > 64 {
        return Err("exchangeInfo rateLimits absent or excessive".into());
    }
    let mut limits = BTreeMap::new();
    for row in response.rate_limits {
        let prefix = match row.rate_limit_type.as_str() {
            "REQUEST_WEIGHT" => "x-mbx-used-weight-",
            "ORDERS" => "x-mbx-order-count-",
            other => return Err(format!("unsupported exchangeInfo rate limit type {other}")),
        };
        let (unit, milliseconds) = match row.interval.as_str() {
            "SECOND" => ("s", 1_000u64),
            "MINUTE" => ("m", 60_000),
            "HOUR" => ("h", 3_600_000),
            "DAY" => ("d", 86_400_000),
            other => {
                return Err(format!(
                    "unsupported exchangeInfo rate limit interval {other}"
                ));
            }
        };
        if row.interval_num == 0 || row.limit == 0 {
            return Err("zero exchangeInfo rate limit interval or capacity".into());
        }
        let window_ms = row
            .interval_num
            .checked_mul(milliseconds)
            .ok_or("exchangeInfo rate limit interval overflow")?;
        let dimension = format!("{prefix}{}{unit}", row.interval_num);
        if limits
            .insert(
                dimension.clone(),
                Limit {
                    window_ms,
                    capacity: row.limit,
                },
            )
            .is_some()
        {
            return Err(format!(
                "duplicate exchangeInfo rate limit dimension {dimension}"
            ));
        }
    }
    pools_from_limits(&limits)?;
    Ok(limits)
}

/// The dynamic REQUEST_WEIGHT dimensions used by the cadence check. Startup
/// may check configured budgets, but only an actual exchangeInfo response is
/// authority for real send admission.
pub fn pools_from_limits(limits: &BTreeMap<String, Limit>) -> Result<Vec<Pool>> {
    let mut pools = Vec::new();
    for (dimension, limit) in limits {
        if !dimension.starts_with("x-mbx-used-weight-") {
            continue;
        }
        if limit.capacity == 0
            || limit.window_ms == 0
            || crate::rest::counter_window_ms(dimension) != Some(limit.window_ms)
        {
            return Err(format!("invalid request-weight dimension {dimension}"));
        }
        pools.push(Pool {
            name: "binance REQUEST_WEIGHT",
            capacity: limit.capacity,
            window_ms: limit.window_ms,
        });
    }
    if pools.is_empty() {
        return Err("exchangeInfo REQUEST_WEIGHT limit absent".into());
    }
    Ok(pools)
}

/// Refuse incompatible current limits without enlarging a user's budget or
/// clearing consumed/reserved requests. A changed window needs a new budget
/// contract; stale dimensions must not remain as apparent protection.
pub fn validate_budget(live: &BTreeMap<String, Limit>, requests: &ManagedRequests) -> Result<()> {
    pools_from_limits(live)?;
    validate_capability_costs(requests)?;
    for (dimension, actual) in live {
        let configured = requests
            .budget
            .limits
            .get(dimension)
            .ok_or_else(|| format!("current Binance rate limit {dimension} is not budgeted"))?;
        if configured.window_ms != actual.window_ms
            || configured.capacity == 0
            || configured.capacity > actual.capacity
        {
            return Err(format!(
                "configured rate limit {dimension} exceeds or differs from exchangeInfo"
            ));
        }
    }
    for dimension in requests.budget.limits.keys() {
        if dimension.starts_with("x-mbx-") && !live.contains_key(dimension) {
            return Err(format!(
                "configured rate limit {dimension} is absent from exchangeInfo"
            ));
        }
    }
    Ok(())
}
/// Runtime capability costs may be stricter than the endpoint contract but
/// must charge every live shared window. Query costs are raised per wire by
/// QueryWeighted; mutations/stream capabilities keep their configured costs.
pub fn validate_capability_costs(requests: &ManagedRequests) -> Result<()> {
    for dimension in requests.budget.limits.keys() {
        let required: &[(&str, u64)] = if dimension.starts_with("x-mbx-used-weight-") {
            &[
                ("cancel", 1),
                ("deadman", 10),
                ("public_read", 20),
                ("listen_key", 1),
            ]
        } else if dimension.starts_with("x-mbx-order-count-") {
            &[("place", 1), ("amend", 1), ("reduce", 1)]
        } else {
            continue;
        };
        for (kind, floor) in required {
            if requests
                .command_costs
                .get(*kind)
                .and_then(|costs| costs.get(dimension))
                .is_none_or(|cost| cost < floor)
            {
                return Err(format!(
                    "{kind} request cost in {dimension} is below official endpoint contract {floor}"
                ));
            }
        }
    }
    Ok(())
}

/// One bounded protective continuation, reserved before any new risk. It
/// covers all configured possible orders (including a pending candidate),
/// both venue sweep types, one full account/history page per kind, per-order
/// queries/cancels, the declared three renewal attempts, stream maintenance,
/// and one reduce when the contract permits it. Further pages, repeated
/// reductions and unbounded retries still need fresh budget; this is never a
/// claim of guaranteed remote cancellation or liquidation.
pub fn protection_footprint(
    config: &mm_core::engine::Config,
    requests: &ManagedRequests,
) -> Result<mm_core::request_budget::Costs> {
    use mm_core::{request_budget::Costs, service::Kind};
    validate_capability_costs(requests)?;
    let count =
        u64::try_from(config.maximum_orders).map_err(|_| "protection order count overflow")?;
    let mut total = Costs::new();
    let mut add = |costs: Costs, times: u64| -> Result<()> {
        for (dimension, cost) in costs {
            if cost == 0 || !requests.budget.limits.contains_key(&dimension) {
                return Err("invalid protective capability cost".into());
            }
            let amount = cost
                .checked_mul(times)
                .ok_or("protection request cost overflow")?;
            let next = total
                .get(&dimension)
                .copied()
                .unwrap_or(0u64)
                .checked_add(amount)
                .ok_or("protection request cost overflow")?;
            total.insert(dimension, next);
        }
        Ok(())
    };
    // Two cancel-all requests, plus bounded ordinary cancels for the existing
    // canonical per-order exit path and their authoritative status queries.
    add(
        Kind::CancelAllOrders.costs(requests)?,
        count.checked_add(2).ok_or("protection count overflow")?,
    )?;
    add(
        Kind::QueryWeighted { weight: ORDER.cost }.costs(requests)?,
        count,
    )?;
    for read in reads(Work::Full) {
        add(
            Kind::QueryWeighted { weight: read.cost }.costs(requests)?,
            1,
        )?;
    }
    if config.contract.fee_schedule.is_some() {
        add(
            Kind::QueryWeighted {
                weight: COMMISSION.cost,
            }
            .costs(requests)?,
            1,
        )?;
    }
    add(
        Kind::Deadman.costs(requests)?,
        mm_core::safety::RENEWALS_MAY_BE_LOST + 1,
    )?;
    for kind in [
        Kind::ListenKey,
        Kind::WsConnect,
        Kind::WsMessage,
        Kind::PublicRead,
    ] {
        add(kind.costs(requests)?, 1)?;
    }
    if config.contract.capabilities.reduce_only_limit
        || config.contract.capabilities.reduce_only_market
    {
        add(
            requests
                .command_costs
                .get("reduce")
                .ok_or("missing reduce request costs")?
                .clone(),
            1,
        )?;
    }
    for (dimension, floor) in &config.requests.budget.protected {
        let current = total.entry(dimension.clone()).or_default();
        *current = (*current).max(*floor);
    }
    Ok(total)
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
    /// A stop's venue sweep (cancel-all of ordinary and conditional orders).
    Sweep,
}
// One cost contract feeds both policy-load analysis and actual wire admission.
const EXCHANGE_INFO: Read = binance("GET /fapi/v1/exchangeInfo", 1);
const ACCOUNT_CONFIG: Read = binance("GET /fapi/v1/accountConfig", 5);
const SYMBOL_CONFIG: Read = binance("GET /fapi/v1/symbolConfig", 5);
const ACCOUNT: Read = binance("GET /fapi/v3/account", 5);
const POSITIONS: Read = binance("GET /fapi/v3/positionRisk", 5);
const OPEN_ORDERS: Read = binance("GET /fapi/v1/openOrders", 1);
const OPEN_ALGO: Read = binance("GET /fapi/v1/openAlgoOrders", 1);
const BRACKETS: Read = binance("GET /fapi/v1/leverageBracket", 1);
const ORDERS: Read = binance("GET /fapi/v1/allOrders", 5);
const FILLS: Read = binance("GET /fapi/v1/userTrades", 5);
const INCOME: Read = binance("GET /fapi/v1/income", 30);
const MARK: Read = binance("GET /fapi/v1/premiumIndex", 1);
const COMMISSION: Read = binance("GET /fapi/v1/commissionRate", 20);
const ORDER: Read = binance("GET /fapi/v1/order", 1);
const TIME: Read = binance("GET /fapi/v1/time", 1);
const DEPTH_1000: Read = binance("GET /fapi/v1/depth (limit=1000)", 20);
const DEADMAN: Read = binance("POST /fapi/v1/countdownCancelAll", 10);
const CANCEL_ORDERS: Read = binance("DELETE /fapi/v1/allOpenOrders", 1);
const CANCEL_ALGO: Read = binance("DELETE /fapi/v1/algoOpenOrders", 1);
const BINANCE_LIGHT: &[Read] = &[
    ACCOUNT_CONFIG,
    SYMBOL_CONFIG,
    ACCOUNT,
    POSITIONS,
    OPEN_ORDERS,
    OPEN_ALGO,
    MARK,
];
const BINANCE_FULL: &[Read] = &[
    EXCHANGE_INFO,
    ACCOUNT_CONFIG,
    SYMBOL_CONFIG,
    ACCOUNT,
    POSITIONS,
    OPEN_ORDERS,
    OPEN_ALGO,
    BRACKETS,
    ORDERS,
    FILLS,
    INCOME,
    ACCOUNT,
    POSITIONS,
    MARK,
];
const BINANCE_COMMISSION: &[Read] = &[COMMISSION];
const BINANCE_DEADMAN: &[Read] = &[DEADMAN];
const BINANCE_SWEEP: &[Read] = &[CANCEL_ORDERS, CANCEL_ALGO];

/// Derive actual read weight from the wire route and the scope on which the
/// documented cost depends. Unknown routes/scopes are refused, not charged 1.
/// A changed official endpoint cost requires updating this explicit contract.
pub fn request_weight(wire: &crate::execution::WireRequest) -> Result<u64> {
    if wire.method != "GET" {
        return Err("weighted query must be a read".into());
    }
    let read = match wire.path.as_str() {
        "/fapi/v1/exchangeInfo" => EXCHANGE_INFO,
        "/fapi/v1/accountConfig" => ACCOUNT_CONFIG,
        "/fapi/v1/symbolConfig" => SYMBOL_CONFIG,
        "/fapi/v3/account" => ACCOUNT,
        "/fapi/v3/positionRisk" => POSITIONS,
        "/fapi/v1/openOrders" => OPEN_ORDERS,
        "/fapi/v1/openAlgoOrders" => OPEN_ALGO,
        "/fapi/v1/leverageBracket" => BRACKETS,
        "/fapi/v1/allOrders" => ORDERS,
        "/fapi/v1/userTrades" => FILLS,
        "/fapi/v1/income" => INCOME,
        "/fapi/v1/premiumIndex" => MARK,
        "/fapi/v1/commissionRate" => COMMISSION,
        "/fapi/v1/order" => ORDER,
        "/fapi/v1/time" => TIME,
        "/fapi/v1/depth" if wire.parameters.get("limit").is_some_and(|v| v == "1000") => DEPTH_1000,
        _ => return Err(format!("no verified query cost contract for {}", wire.path)),
    };
    if matches!(
        wire.path.as_str(),
        "/fapi/v1/openOrders"
            | "/fapi/v1/openAlgoOrders"
            | "/fapi/v1/premiumIndex"
            | "/fapi/v1/leverageBracket"
            | "/fapi/v1/allOrders"
            | "/fapi/v1/userTrades"
            | "/fapi/v1/commissionRate"
            | "/fapi/v1/order"
            | "/fapi/v1/depth"
    ) && wire.parameters.get("symbol").is_none_or(|s| s.is_empty())
    {
        return Err(format!(
            "query cost requires symbol scope for {}",
            wire.path
        ));
    }
    Ok(read.cost)
}
/// The documented Binance reads for `work`, at their fewest.
pub fn reads(work: Work) -> &'static [Read] {
    match work {
        Work::Light => BINANCE_LIGHT,
        Work::Full => BINANCE_FULL,
        Work::Commission => BINANCE_COMMISSION,
        Work::Deadman => BINANCE_DEADMAN,
        Work::Sweep => BINANCE_SWEEP,
    }
}
/// Cost of one work item in any current REQUEST_WEIGHT window.
pub fn cost(work: Work, _pool: Pool) -> u64 {
    work_cost_with_floor(work, 0)
}
/// Actual weighted service admission keeps any stricter configured cost floor.
/// Use the same sum when checking startup cadence and protection resources.
pub fn work_cost_with_floor(work: Work, floor: u64) -> u64 {
    reads(work)
        .iter()
        .map(|r| r.cost.max(floor))
        .fold(0, u64::saturating_add)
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
            .filter(|(_, n, c)| *n > 0 && *c > 0)
            .map(|(work, n, c)| format!("{n} {work:?} × {c} = {}", n.saturating_mul(*c)))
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
/// `renewal_interval_ms` in the Binance request-weight pool. Without light refreshes every
/// cycle is a full one (with the commission read, when bound) once per
/// `refresh_ms`. With them: a light refresh once per `refresh_ms`, a full
/// cycle once per `full_spacing_ms` and a commission read once per
/// `commission_refresh_ms`.
pub fn loads(
    binding: &Binding,
    policy: &Policy,
    renewal_interval_ms: u64,
    pools: &[Pool],
) -> Vec<Load> {
    let commission = crate::auto_recovery::reads_commission(binding);
    pools
        .iter()
        .map(|&pool| {
            let window = pool.window_ms;
            let mut parts = Vec::new();
            match &policy.light {
                None => {
                    let cycles = per_window(window, policy.refresh_ms);
                    parts.push((Work::Full, cycles, cost(Work::Full, pool)));
                    if commission {
                        parts.push((Work::Commission, cycles, cost(Work::Commission, pool)));
                    }
                }
                Some(light) => {
                    parts.push((
                        Work::Light,
                        per_window(window, policy.refresh_ms),
                        cost(Work::Light, pool),
                    ));
                    parts.push((
                        Work::Full,
                        per_window(window, light.full_spacing_ms),
                        cost(Work::Full, pool),
                    ));
                    if commission {
                        parts.push((
                            Work::Commission,
                            per_window(window, light.commission_refresh_ms),
                            cost(Work::Commission, pool),
                        ));
                    }
                }
            }
            parts.push((
                Work::Deadman,
                per_window(window, renewal_interval_ms),
                cost(Work::Deadman, pool),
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
/// of the Binance request-weight pool, naming the numbers.
pub fn check(
    binding: &Binding,
    policy: &Policy,
    renewal_interval_ms: u64,
    pools: &[Pool],
) -> Result<()> {
    if pools.is_empty() || pools.iter().any(|p| p.capacity == 0 || p.window_ms == 0) {
        return Err("request load requires nonzero current limits".into());
    }
    for load in loads(binding, policy, renewal_interval_ms, pools) {
        if load.total > load.allowed() {
            return Err(format!(
                "execution.recovery against Binance's documented request costs: {}; \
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

    // Fixed arithmetic fixture, never an exchange capacity default.
    const FIXTURE_POOL: Pool = Pool {
        name: "binance REQUEST_WEIGHT",
        capacity: 2400,
        window_ms: 60_000,
    };

    fn binding(fees: bool) -> Binding {
        let raw = include_str!("../../../tests/fixtures/binance-core-config.json");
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
        let w = FIXTURE_POOL;
        assert_eq!(cost(Work::Light, w), 23);
        assert_eq!(cost(Work::Full, w), 75);
        assert_eq!(cost(Work::Commission, w), 20);
        assert_eq!(cost(Work::Deadman, w), 10);
        // The reads a cycle sends, as `auto_recovery` counts them.
        let b = binding(true);
        assert_eq!(
            reads(Work::Full).len() as u64,
            crate::auto_recovery::full_queries_without_commission(&b)
        );
        assert_eq!(
            reads(Work::Light).len() as u64,
            crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH
        );
        assert_eq!(
            reads(Work::Light).len() as u64,
            crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH
        );
        assert_eq!(
            reads(Work::Full).len() as u64,
            crate::auto_recovery::full_queries_without_commission(&binding(false))
        );
    }

    /// The previous configuration (a full cycle every 400 ms, every 1000 ms)
    /// does not fit Binance's shared request-weight pool; the numbers are named.
    #[test]
    fn full_cycles_every_refresh_are_refused_with_the_numbers() {
        let b = binding(true);
        // 151 × (75 + 20) + 20 × 10 = 14545 against 1800.
        let error = check(&b, &policy(400, None), 3_100, &[FIXTURE_POOL]).unwrap_err();
        assert!(
            error.contains("binance REQUEST_WEIGHT (2400 per 60000 ms)"),
            "{error}"
        );
        assert!(error.contains("151 Full × 75 = 11325"), "{error}");
        assert!(error.contains("151 Commission × 20 = 3020"), "{error}");
        assert!(error.contains("= 14545, allowed 1800"), "{error}");
        let error = check(&b, &policy(1_000, None), 3_100, &[FIXTURE_POOL]).unwrap_err();
        assert!(error.contains("61 Full × 75"), "{error}");
        let no_commission = binding(false);
        let loads = loads(&no_commission, &policy(400, None), 3_100, &[FIXTURE_POOL]);
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].total, 151 * 75 + 20 * 10);
        let error = check(&no_commission, &policy(400, None), 3_100, &[FIXTURE_POOL]).unwrap_err();
        assert!(error.contains("= 11525, allowed 1800"), "{error}");
    }

    /// Light refreshes between spaced full cycles fit, at the margins the
    /// examples use; one step closer and they are refused.
    #[test]
    fn light_refreshes_with_spaced_full_cycles_fit_and_the_margin_is_tight() {
        let b = binding(true);
        let light = |spacing: u64| {
            Some(LightPolicy {
                full_refresh_ms: 30_000,
                full_spacing_ms: spacing,
                full_valid_ms: 40_000,
                commission_refresh_ms: 600_000,
            })
        };
        // 31 × 23 + 6 × 75 + 1 × 20 + 20 × 10 = 1383.
        let load = &loads(&b, &policy(2_000, light(12_000)), 3_100, &[FIXTURE_POOL])[0];
        assert_eq!(load.total, 1_383, "{}", load.describe());
        assert!(check(&b, &policy(2_000, light(12_000)), 3_100, &[FIXTURE_POOL]).is_ok());
        // 13 full cycles a minute: 1908.
        let error = check(&b, &policy(2_000, light(5_000)), 3_100, &[FIXTURE_POOL]).unwrap_err();
        assert!(error.contains("13 Full × 75"), "{error}");
        let no_commission = binding(false);
        assert_eq!(
            loads(
                &no_commission,
                &policy(400, light(45_000)),
                3_100,
                &[FIXTURE_POOL]
            )
            .len(),
            1
        );
        let error = check(
            &no_commission,
            &policy(400, light(40_000)),
            3_100,
            &[FIXTURE_POOL],
        )
        .unwrap_err();
        assert!(error.contains("REQUEST_WEIGHT"), "{error}");
    }

    #[test]
    fn official_windows_and_capacities_are_read_without_example_defaults() {
        let raw = br#"{"rateLimits":[
            {"rateLimitType":"REQUEST_WEIGHT","interval":"MINUTE","intervalNum":2,"limit":731},
            {"rateLimitType":"REQUEST_WEIGHT","interval":"SECOND","intervalNum":10,"limit":111},
            {"rateLimitType":"ORDERS","interval":"DAY","intervalNum":1,"limit":987}
        ]}"#;
        let limits = parse_limits(raw).unwrap();
        assert_eq!(
            limits["x-mbx-used-weight-2m"],
            Limit {
                capacity: 731,
                window_ms: 120_000
            }
        );
        assert_eq!(limits["x-mbx-order-count-1d"].window_ms, 86_400_000);
        let pools = pools_from_limits(&limits).unwrap();
        assert_eq!(pools.len(), 2);
        assert!(
            pools
                .iter()
                .any(|p| p.capacity == 111 && p.window_ms == 10_000)
        );
        assert!(parse_limits(br#"{}"#).is_err());
        assert!(parse_limits(br#"{"rateLimits":[]}"#).is_err());
        let row = serde_json::json!({"rateLimitType":"REQUEST_WEIGHT","interval":"MINUTE","intervalNum":1,"limit":731});
        for (field, value) in [
            ("limit", serde_json::json!(0)),
            ("intervalNum", serde_json::json!(0)),
            ("intervalNum", serde_json::json!(u64::MAX)),
            ("rateLimitType", serde_json::json!("UNKNOWN")),
            ("interval", serde_json::json!("WEEK")),
        ] {
            let mut invalid = row.clone();
            invalid[field] = value;
            assert!(
                parse_limits(
                    &serde_json::to_vec(&serde_json::json!({"rateLimits":[invalid]})).unwrap()
                )
                .is_err()
            );
        }
        assert!(
            parse_limits(
                &serde_json::to_vec(&serde_json::json!({"rateLimits":[row.clone(),row]})).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn live_limits_never_enlarge_or_reset_local_budgets() {
        let live = BTreeMap::from([(
            "x-mbx-used-weight-1m".into(),
            Limit {
                capacity: 700,
                window_ms: 60_000,
            },
        )]);
        let mut requests = ManagedRequests {
            budget: mm_core::request_budget::RequestBudget::new(1, live.clone(), 16, 16).unwrap(),
            command_costs: BTreeMap::from([
                (
                    "cancel".into(),
                    BTreeMap::from([("x-mbx-used-weight-1m".into(), 1)]),
                ),
                (
                    "deadman".into(),
                    BTreeMap::from([("x-mbx-used-weight-1m".into(), 10)]),
                ),
                (
                    "public_read".into(),
                    BTreeMap::from([("x-mbx-used-weight-1m".into(), 20)]),
                ),
                (
                    "listen_key".into(),
                    BTreeMap::from([("x-mbx-used-weight-1m".into(), 1)]),
                ),
            ]),
        };
        requests
            .budget
            .limits
            .get_mut("x-mbx-used-weight-1m")
            .unwrap()
            .capacity = 600;
        requests
            .budget
            .protected
            .insert("x-mbx-used-weight-1m".into(), 100);
        let before = serde_json::to_vec(&requests).unwrap();
        validate_budget(&live, &requests).unwrap();
        assert_eq!(serde_json::to_vec(&requests).unwrap(), before);
        requests
            .budget
            .limits
            .get_mut("x-mbx-used-weight-1m")
            .unwrap()
            .capacity = 701;
        assert!(validate_budget(&live, &requests).is_err());
        requests
            .budget
            .limits
            .get_mut("x-mbx-used-weight-1m")
            .unwrap()
            .capacity = 600;
        requests
            .budget
            .limits
            .get_mut("x-mbx-used-weight-1m")
            .unwrap()
            .window_ms = 120_000;
        assert!(validate_budget(&live, &requests).is_err());
        requests.budget.limits = live.clone();
        requests.budget.limits.insert(
            "x-mbx-order-count-10s".into(),
            Limit {
                capacity: 10,
                window_ms: 10_000,
            },
        );
        assert!(validate_budget(&live, &requests).is_err());
        requests.budget.limits.clear();
        assert!(validate_budget(&live, &requests).is_err());
    }

    #[test]
    fn wire_scope_and_policy_tables_share_the_same_cost_contract() {
        let mut wire = crate::execution::WireRequest {
            method: "GET".into(),
            path: "/fapi/v1/income".into(),
            parameters: BTreeMap::new(),
        };
        assert_eq!(request_weight(&wire).unwrap(), INCOME.cost);
        assert_eq!(request_weight(&wire).unwrap(), 30);
        wire.path = "/fapi/v1/openOrders".into();
        assert!(request_weight(&wire).is_err());
        wire.parameters.insert("symbol".into(), "BTCUSDC".into());
        assert_eq!(request_weight(&wire).unwrap(), OPEN_ORDERS.cost);
        wire.path = "/fapi/v1/depth".into();
        assert!(request_weight(&wire).is_err());
        wire.parameters.insert("limit".into(), "1000".into());
        assert_eq!(request_weight(&wire).unwrap(), 20);
        wire.path = "/unknown".into();
        assert!(request_weight(&wire).is_err());
        wire.path = "/fapi/v1/income".into();
        wire.method = "POST".into();
        assert!(request_weight(&wire).is_err());
        assert_eq!(work_cost_with_floor(Work::Full, 5), 95);
    }

    #[test]
    fn protection_footprint_covers_wire_costs_and_preserves_local_resources() {
        let raw: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-execution-config.json"
        ))
        .unwrap();
        let mut config: mm_core::engine::Config =
            serde_json::from_value(raw["core"].clone()).unwrap();
        let before = serde_json::to_vec(&config.requests).unwrap();
        let first = protection_footprint(&config, &config.requests).unwrap();
        let query_floor = config.requests.command_costs["query"]["x-mbx-used-weight-1m"];
        assert!(
            first["x-mbx-used-weight-1m"]
                >= config.maximum_orders as u64 * (1 + query_floor)
                    + work_cost_with_floor(Work::Full, query_floor)
                    + COMMISSION.cost
                    + 30
                    + 2
        );
        assert_eq!(serde_json::to_vec(&config.requests).unwrap(), before);
        config.maximum_orders += 1;
        let second = protection_footprint(&config, &config.requests).unwrap();
        assert_eq!(
            second["x-mbx-used-weight-1m"] - first["x-mbx-used-weight-1m"],
            query_floor + 1
        );
        config
            .requests
            .command_costs
            .get_mut("deadman")
            .unwrap()
            .insert("x-mbx-used-weight-1m".into(), 9);
        assert!(protection_footprint(&config, &config.requests).is_err());
    }
}
