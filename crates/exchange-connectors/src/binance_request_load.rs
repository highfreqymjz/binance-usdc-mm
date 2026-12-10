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
//! no order lookups. The check leaves every window the standing reserve
//! (`standing_reserve`: the bounded protective continuation, at least the
//! configured protected floor, and one round of the ordinary command
//! connection's cancels, identity checks and setup, at their configured
//! costs); further pages and lookups come on top of the background load and
//! wait for budget like any request. A cycle that runs out of budget waits
//! and may be abandoned (the account stays locked). Not verified against the
//! live Binance endpoint.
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
    /// The standing reserve of this window (`standing_reserve`), which a
    /// background load may not take.
    pub reserved: u64,
}

/// The part of a request window a background load (recovery reads, deadman
/// renewals, light account reads) may take: its capacity less the standing
/// reserve in that window. One rule for the REST weight pools, the
/// WebSocket API weight pools and every configured budget dimension.
pub fn background_allowance(capacity: u64, reserved: u64) -> u64 {
    capacity.saturating_sub(reserved)
}

/// What every request window keeps from a background load, per configured
/// dimension, from configured costs only: the bounded protective
/// continuation (`protection_footprint`: cancels, per-order status queries,
/// one full reconciliation, the renewal attempts, stream maintenance and a
/// reduce, never below the configured protected floor `core.requests.budget
/// .protected`, which bounds the same protective demand from below and is not
/// added to it again), plus one round of the ordinary command connection's
/// own requests: an ordinary cancel (`ws_cancel`) and an identity check
/// (`ws_order_status`) for each possible order, and its setup
/// (`ws_command_handshake`, `ws_command_logon`). Replaces a fixed share of
/// the window.
pub fn standing_reserve(
    config: &mm_core::engine::Config,
    requests: &ManagedRequests,
) -> Result<mm_core::request_budget::Costs> {
    let mut reserve = protection_footprint(config, requests)?;
    let orders = u64::try_from(config.maximum_orders).map_err(|_| "reserve order count overflow")?;
    for (kind, times) in [
        ("ws_cancel", orders),
        ("ws_order_status", orders),
        ("ws_command_handshake", 1),
        ("ws_command_logon", 1),
    ] {
        let costs = requests.command_costs.get(kind)
            .ok_or_else(|| format!("missing {kind} request costs"))?;
        for (dimension, cost) in costs {
            if !requests.budget.limits.contains_key(dimension) {
                continue;
            }
            let amount = cost.checked_mul(times).ok_or("reserve request cost overflow")?;
            let total = reserve.entry(dimension.clone()).or_default();
            *total = total.checked_add(amount).ok_or("reserve request cost overflow")?;
        }
    }
    Ok(reserve)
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
/// `root` is the parsed exchangeInfo reply.
pub fn parse_limits(root: &serde_json::Value) -> Result<BTreeMap<String, Limit>> {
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
    let response = Response::deserialize(root)
        .map_err(|e| format!("invalid exchangeInfo rateLimits: {e}"))?;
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
    pools_from_limits(&limits, &BTreeMap::new())?;
    Ok(limits)
}

/// Parse the account-specific `/fapi/v1/rateLimit/order` response into the
/// same counter dimensions used by Binance's `X-MBX-ORDER-COUNT-*` headers.
pub fn parse_order_rate_limits(raw: &[u8]) -> Result<BTreeMap<String, Limit>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        rate_limit_type: String,
        interval: String,
        interval_num: u64,
        limit: u64,
    }

    let rows: Vec<Row> = serde_json::from_slice(raw)
        .map_err(|e| format!("invalid Binance order rate limits: {e}"))?;
    if rows.is_empty() || rows.len() > 16 {
        return Err("Binance order rate limits absent or excessive".into());
    }

    let mut limits = BTreeMap::new();
    for row in rows {
        if row.rate_limit_type != "ORDERS" || row.interval_num == 0 || row.limit == 0 {
            return Err("invalid Binance user order rate limit".into());
        }
        let (unit, milliseconds) = match row.interval.as_str() {
            "SECOND" => ("s", 1_000u64),
            "MINUTE" => ("m", 60_000u64),
            "HOUR" => ("h", 3_600_000u64),
            "DAY" => ("d", 86_400_000u64),
            other => return Err(format!("unsupported order rate limit interval {other}")),
        };
        let window_ms = row
            .interval_num
            .checked_mul(milliseconds)
            .ok_or("Binance order rate limit interval overflow")?;
        let dimension = format!("x-mbx-order-count-{}{unit}", row.interval_num);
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
            return Err(format!("duplicate Binance order rate limit {dimension}"));
        }
    }
    Ok(limits)
}

/// Require local admission budgets to cover every account-specific order
/// counter dimension without configuring a larger capacity than Binance.
pub fn validate_order_rate_limits(
    live: &BTreeMap<String, Limit>,
    requests: &ManagedRequests,
) -> Result<()> {
    for (dimension, actual) in live {
        let configured = requests
            .budget
            .limits
            .get(dimension)
            .ok_or_else(|| format!("Binance user order limit {dimension} is not budgeted"))?;
        if configured.window_ms != actual.window_ms
            || configured.capacity == 0
            || configured.capacity > actual.capacity
        {
            return Err(format!(
                "configured order rate limit {dimension} exceeds or differs from Binance"
            ));
        }
    }
    for dimension in requests.budget.limits.keys() {
        if dimension.starts_with("x-mbx-order-count-") && !live.contains_key(dimension) {
            return Err(format!(
                "configured Binance order limit {dimension} is absent from rateLimit/order"
            ));
        }
    }
    Ok(())
}

/// The dynamic REQUEST_WEIGHT dimensions used by the cadence check. Startup
/// may check configured budgets, but only an actual exchangeInfo response is
/// authority for real send admission.
pub fn pools_from_limits(
    limits: &BTreeMap<String, Limit>,
    reserve: &mm_core::request_budget::Costs,
) -> Result<Vec<Pool>> {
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
            reserved: reserve.get(dimension).copied().unwrap_or(0),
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
    pools_from_limits(live, &BTreeMap::new())?;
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
        } else if dimension.starts_with(WS_WEIGHT_PREFIX) {
            // The WebSocket API's own weight: its commands and setup, and a
            // REST cancel, which the venue counts against the same limit
            // ("REST single/batch order place/modify/cancel requests are
            // counted against the same limit as WebSocket API requests").
            &[
                ("cancel", WS_ORDER_CANCEL.ip_weight),
                ("ws_cancel", WS_ORDER_CANCEL.ip_weight),
                ("ws_command_handshake", WS_HANDSHAKE.ip_weight),
                ("ws_command_logon", WS_SESSION_LOGON.ip_weight),
                ("ws_order_status", WS_ORDER_STATUS.ip_weight),
                ("ws_account_read", WS_ACCOUNT_READ),
            ]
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
    protection_footprint_for_scope(config, requests,
        config.contract.capabilities.reduce_only_limit || config.contract.capabilities.reduce_only_market)
}

pub(crate) fn protection_footprint_for_scope(
    config: &mm_core::engine::Config,
    requests: &ManagedRequests,
    includes_reduce: bool,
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
    if includes_reduce {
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
const API_TRADING_STATUS: Read = binance("GET /fapi/v1/apiTradingStatus", 10);
const ORDER_RATE_LIMIT: Read = binance("GET /fapi/v1/rateLimit/order", 1);
// Conservative positive local charge for the funding metadata request.
const FUNDING_INFO: Read = binance("GET /fapi/v1/fundingInfo", 1);
const FUNDING_HISTORY: Read = binance("GET /fapi/v1/fundingRate", 10);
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
    API_TRADING_STATUS,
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
    API_TRADING_STATUS,
    ORDER_RATE_LIMIT,
    FUNDING_HISTORY,
    FUNDING_INFO,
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
        "/fapi/v1/apiTradingStatus" if wire.parameters.contains_key("symbol") => {
            binance("GET /fapi/v1/apiTradingStatus (symbol scoped)", 1)
        }
        "/fapi/v1/apiTradingStatus" => API_TRADING_STATUS,
        "/fapi/v1/rateLimit/order" => ORDER_RATE_LIMIT,
        "/fapi/v1/fundingInfo" => FUNDING_INFO,
        "/fapi/v1/fundingRate" => {
            let limit = wire.parameters.get("limit")
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or("funding history query requires a numeric limit")?;
            let cost = match limit {
                0 => return Err("funding history limit must be positive".into()),
                1..=99 => 1,
                100..=499 => 5,
                500..=1000 => 10,
                _ => 20,
            };
            binance("GET /fapi/v1/fundingRate", cost)
        }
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
            | "/fapi/v1/fundingRate"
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
    /// The pool less its standing reserve (`background_allowance`).
    pub fn allowed(&self) -> u64 {
        background_allowance(self.pool.capacity, self.pool.reserved)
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

fn scheduler_loads(
    binding: &Binding,
    policy: &Policy,
    renewal_interval_ms: Option<u64>,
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
            if let Some(interval) = renewal_interval_ms {
                parts.push((Work::Deadman, per_window(window, interval), cost(Work::Deadman, pool)));
            }
            let total = parts
                .iter()
                .map(|(_, n, c)| n.saturating_mul(*c))
                .fold(0u64, u64::saturating_add);
            Load { pool, parts, total }
        })
        .collect()
}
/// Refuses a recovery policy whose documented load does not leave the
/// Binance request-weight pool its standing reserve, naming the numbers.
pub fn check(
    binding: &Binding,
    policy: &Policy,
    renewal_interval_ms: u64,
    pools: &[Pool],
) -> Result<()> {
    check_scheduler(binding, policy, Some(renewal_interval_ms), pools)
}

pub(crate) fn check_scheduler(
    binding: &Binding,
    policy: &Policy,
    renewal_interval_ms: Option<u64>,
    pools: &[Pool],
) -> Result<()> {
    if pools.is_empty() || pools.iter().any(|p| p.capacity == 0 || p.window_ms == 0) {
        return Err("request load requires nonzero current limits".into());
    }
    for load in scheduler_loads(binding, policy, renewal_interval_ms, pools) {
        if load.allowed() == 0 && load.total > 0 {
            return Err(format!(
                "execution.recovery: the standing reserve {} of {} takes its whole \
                 window ({} per {} ms), so no background load fits; the request \
                 budget's standing reserve must be smaller than the exchange's \
                 current limit",
                load.pool.reserved, load.pool.name, load.pool.capacity, load.pool.window_ms
            ));
        }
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

/// Binance USDⓈ-M WebSocket API (ws-fapi) costs of the ordinary order
/// commands, from the official documentation (read 2026-12-09; live
/// verification against the account's `rateLimits` remains required):
/// - general information, rate limits, session.logon:
///   <https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-api-general-info>
/// - `order.place`: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/New-Order>
///   ("IP Weight 0"; counts toward ORDERS)
/// - `order.modify`: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Modify-Order>
///   ("1 on 10s order rate limit; 1 on 1min order rate limit; 0 on IP rate limit")
/// - `order.cancel`: <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Cancel-Order>
///   ("IP Weight 1"; no ORDERS cost is stated)
///
/// Pools (general information): ORDERS is counted per UID and shared with
/// the REST API, so it keeps the REST counter dimensions
/// (`x-mbx-order-count-*`, one budget for both protocols). REQUEST_WEIGHT is
/// counted per IP, and the WebSocket API's IP weight is not shared with the
/// REST API's, except that REST single/batch order place/modify/cancel
/// count against the WebSocket limit: its dimensions are kept apart
/// (`WS_WEIGHT_PREFIX`) so neither pool is charged for the other. A cost the
/// documentation does not state is not charged; the counts every response
/// carries (`rateLimits`, on by default) reconcile the budget with the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WsCost {
    pub method: &'static str,
    /// Weight in every WebSocket API REQUEST_WEIGHT window.
    pub ip_weight: u64,
}

/// Counter dimensions of the WebSocket API's own IP weight pool.
pub const WS_WEIGHT_PREFIX: &str = "ws-fapi-used-weight-";
pub const WS_ORDER_CANCEL: WsCost = WsCost { method: "order.cancel", ip_weight: 1 };
/// "session.logon … Weight: 2" (Ed25519 keys only).
pub const WS_SESSION_LOGON: WsCost = WsCost { method: "session.logon", ip_weight: 2 };
/// "WebSocket handshake attempt costs 5 weight."
pub const WS_HANDSHAKE: WsCost = WsCost { method: "handshake", ip_weight: 5 };
/// `order.status` "IP Weight 1"
/// (https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Query-Order,
/// read 2026-12-10).
pub const WS_ORDER_STATUS: WsCost = WsCost { method: "order.status", ip_weight: 1 };

/// `v2/account.status` (Account Information V2) "Weight: 5"
/// (https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api/Account-Information-V2,
/// read 2026-12-09): the light refresh's account read, the same snapshot
/// as REST `GET /fapi/v3/account` (`ACCOUNT`, 5 in the REST pool).
pub const WS_ACCOUNT_STATUS: WsCost = WsCost { method: "v2/account.status", ip_weight: 5 };
/// `v2/account.position` (Position Information V2) "Weight: 5"
/// (https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Position-Info-V2,
/// read 2026-12-09): the light refresh's position read, the same rows as
/// REST `GET /fapi/v3/positionRisk` (`POSITIONS`, 5 in the REST pool).
pub const WS_ACCOUNT_POSITION: WsCost = WsCost { method: "v2/account.position", ip_weight: 5 };
/// The cost of one `Kind::WsAccountRead` (`ws_account_read`): either read.
pub const WS_ACCOUNT_READ: u64 = if WS_ACCOUNT_STATUS.ip_weight > WS_ACCOUNT_POSITION.ip_weight {
    WS_ACCOUNT_STATUS.ip_weight
} else {
    WS_ACCOUNT_POSITION.ip_weight
};
/// The light refresh's two account reads on the command connection in
/// every WebSocket API weight window (`WS_WEIGHT_PREFIX`) of `limits`, at
/// most the window less its standing reserve as for the REST pool
/// (`background_allowance`; `reserve` from `standing_reserve`: ordinary
/// cancels, identity checks and connection setup). The REST load check (`check_scheduler`) keeps the same two reads
/// in `Work::Light`: without a sending command connection the light
/// refresh reads them over REST (`auto_recovery::Io::account_read`).
pub fn check_ws_light(
    policy: &Policy,
    limits: &BTreeMap<String, Limit>,
    reserve: &mm_core::request_budget::Costs,
) -> Result<()> {
    if policy.light.is_none() {
        return Ok(());
    }
    let each = WS_ACCOUNT_STATUS.ip_weight.saturating_add(WS_ACCOUNT_POSITION.ip_weight);
    for (dimension, limit) in limits {
        if !dimension.starts_with(WS_WEIGHT_PREFIX) {
            continue;
        }
        let refreshes = per_window(limit.window_ms, policy.refresh_ms);
        let total = refreshes.saturating_mul(each);
        let allowed = background_allowance(limit.capacity, reserve.get(dimension).copied().unwrap_or(0));
        if total > allowed {
            return Err(format!(
                "execution.recovery light refreshes against the WebSocket API weight {dimension} \
                 ({} per {} ms): {refreshes} refreshes × {each} = {total}, allowed {allowed}; \
                 lengthen recovery.refresh_ms",
                limit.capacity, limit.window_ms
            ));
        }
    }
    Ok(())
}
/// The counter dimension of one rate-limit row: REQUEST_WEIGHT rows of the
/// WebSocket API in its own pool, ORDERS rows in the shared UID counters.
fn ws_dimension(rate_limit_type: &str, interval: &str, interval_num: u64) -> Result<(String, u64)> {
    let prefix = match rate_limit_type {
        "REQUEST_WEIGHT" => WS_WEIGHT_PREFIX,
        "ORDERS" => "x-mbx-order-count-",
        other => return Err(format!("unsupported WebSocket API rate limit type {other}")),
    };
    let (unit, milliseconds) = match interval {
        "SECOND" => ("s", 1_000u64),
        "MINUTE" => ("m", 60_000),
        "HOUR" => ("h", 3_600_000),
        "DAY" => ("d", 86_400_000),
        other => return Err(format!("unsupported WebSocket API rate limit interval {other}")),
    };
    if interval_num == 0 {
        return Err("zero WebSocket API rate limit interval".into());
    }
    let window_ms = interval_num.checked_mul(milliseconds).ok_or("WebSocket API rate limit interval overflow")?;
    Ok((format!("{prefix}{interval_num}{unit}"), window_ms))
}

/// The `rateLimits` array of one WebSocket API response: each window's
/// limit and the venue's current count in it, by counter dimension.
pub fn parse_ws_rate_limits(rate_limits: &serde_json::Value) -> Result<BTreeMap<String, (Limit, u64)>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        rate_limit_type: String,
        interval: String,
        interval_num: u64,
        limit: u64,
        count: u64,
    }
    let rows = Vec::<Row>::deserialize(rate_limits)
        .map_err(|e| format!("invalid WebSocket API rateLimits: {e}"))?;
    let mut windows = BTreeMap::new();
    for row in rows {
        if row.limit == 0 {
            return Err("zero WebSocket API rate limit capacity".into());
        }
        let (dimension, window_ms) = ws_dimension(&row.rate_limit_type, &row.interval, row.interval_num)?;
        if windows.insert(dimension.clone(), (Limit { window_ms, capacity: row.limit }, row.count)).is_some() {
            return Err(format!("duplicate WebSocket API rate limit dimension {dimension}"));
        }
    }
    Ok(windows)
}


#[cfg(test)]
mod ws_cost_tests {
    use super::*;

    /// The documented response rows: WebSocket weight in its own pool,
    /// ORDERS in the counters REST uses.
    #[test]
    fn ws_commands_charge_their_documented_pools_only() {
        let rows = serde_json::json!([
            {"rateLimitType": "REQUEST_WEIGHT", "interval": "MINUTE", "intervalNum": 1, "limit": 2400, "count": 3},
            {"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300, "count": 1},
            {"rateLimitType": "ORDERS", "interval": "MINUTE", "intervalNum": 1, "limit": 1200, "count": 0},
        ]);
        let windows = parse_ws_rate_limits(&rows).unwrap();
        assert_eq!(windows["ws-fapi-used-weight-1m"], (Limit { window_ms: 60_000, capacity: 2400 }, 3));
        assert_eq!(windows["x-mbx-order-count-10s"], (Limit { window_ms: 10_000, capacity: 300 }, 1));
        assert_eq!(windows["x-mbx-order-count-1m"].1, 0);
        // The ORDERS dimensions are the ones exchangeInfo gives REST.
        let rest = parse_limits(&serde_json::json!({"rateLimits": [
            {"rateLimitType": "REQUEST_WEIGHT", "interval": "MINUTE", "intervalNum": 1, "limit": 2400},
            {"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300},
        ]})).unwrap();
        assert!(rest.contains_key("x-mbx-order-count-10s") && !rest.contains_key("ws-fapi-used-weight-1m"));
    }

    #[test]
    fn malformed_ws_rate_limits_are_refused() {
        for rows in [
            serde_json::json!([{"rateLimitType": "RAW_REQUESTS", "interval": "MINUTE", "intervalNum": 1, "limit": 1, "count": 0}]),
            serde_json::json!([{"rateLimitType": "ORDERS", "interval": "WEEK", "intervalNum": 1, "limit": 1, "count": 0}]),
            serde_json::json!([{"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 0, "limit": 1, "count": 0}]),
            serde_json::json!([{"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 0, "count": 0}]),
            serde_json::json!([
                {"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300, "count": 0},
                {"rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300, "count": 1},
            ]),
            serde_json::json!({"rateLimitType": "ORDERS"}),
        ] {
            assert!(parse_ws_rate_limits(&rows).is_err(), "{rows}");
        }
    }
}

#[cfg(test)]
mod order_rate_limit_tests {
    use super::{Work, parse_order_rate_limits, reads, request_weight};
    use crate::execution::WireRequest;
    use std::collections::BTreeMap;

    #[test]
    fn parses_user_order_counter_dimensions_and_rejects_bad_rows() {
        let parsed = parse_order_rate_limits(
            br#"[{"rateLimitType":"ORDERS","interval":"SECOND","intervalNum":10,"limit":120},{"rateLimitType":"ORDERS","interval":"DAY","intervalNum":1,"limit":200000}]"#,
        )
        .unwrap();
        assert_eq!(parsed["x-mbx-order-count-10s"].capacity, 120);
        assert_eq!(parsed["x-mbx-order-count-1d"].window_ms, 86_400_000);
        assert!(parse_order_rate_limits(br#"[]"#).is_err());
        assert!(parse_order_rate_limits(
            br#"[{"rateLimitType":"REQUEST_WEIGHT","interval":"MINUTE","intervalNum":1,"limit":100}]"#
        )
        .is_err());

        assert!(reads(Work::Light)
            .iter()
            .any(|read| read.endpoint == "GET /fapi/v1/apiTradingStatus"));
        assert!(reads(Work::Full)
            .iter()
            .any(|read| read.endpoint == "GET /fapi/v1/rateLimit/order"));
        let status = WireRequest {
            method: "GET".into(),
            path: "/fapi/v1/apiTradingStatus".into(),
            parameters: BTreeMap::new(),
        };
        assert_eq!(request_weight(&status).unwrap(), 10);
    }
}
