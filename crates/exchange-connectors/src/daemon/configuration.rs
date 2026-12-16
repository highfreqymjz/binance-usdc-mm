use super::*;

/// Bind the execution ceiling to the same authorized release as installation.
/// A modified instance cannot extend its health grant or increase leverage.
#[derive(Deserialize)]
struct ReleaseScope {
    symbol: String,
    leverage: u32,
    safety_policy: ReleaseHealth,
}
#[derive(Deserialize)]
struct ReleaseHealth {
    health_ttl_ms: u64,
}
fn release_scope() -> Result<&'static ReleaseScope> {
    // Only the embedded authorization is immutable. Check the supplied
    // instance, contract and recovery settings on every validation.
    static SCOPE: std::sync::OnceLock<Result<ReleaseScope>> = std::sync::OnceLock::new();
    SCOPE.get_or_init(|| {
        serde_json::from_str(include_str!("../../../../deploy/live.json"))
            .map_err(|error| format!("invalid release scope: {error}"))
    }).as_ref().map_err(Clone::clone)
}
/// Timing of a service that can hold orders, checked before it starts: each
/// rule names the values that contradict each other.
///
/// - Every request completes within `maximum_admission_ms`, which therefore
///   covers the HTTP `timeout_ms`, and the fencing lease outlives three of
///   them (`driver::Driver::with_claim`).
/// - A deadman renewal is sent only if, admitted now, it completes before
///   every health deadline (`driver::deadman_write_fits`). Account health
///   lasts `recovery.health_ttl_ms` from a recovery commit; the transport
///   deadlines it carries run from the last heartbeat before that commit,
///   up to `ping_interval_ms` earlier on a quiet connection. The next
///   commit comes at most `refresh_ms` after the previous one, plus one
///   in-flight write that delays the next cycle's start
///   (`maximum_admission_ms`), plus the cycle itself (`maximum_cycle_ms`),
///   which must outlast one ping interval: its commit waits for a private
///   heartbeat after the account reads (`auto_recovery`).
///   So in steady state a renewal fits only if
///   `refresh_ms + maximum_cycle_ms + ping_interval_ms + 2 × maximum_admission_ms`
///   stays below `health_ttl_ms`. Otherwise renewals are skipped near the
///   end of every health period (`Driver::renewal_fits_health`).
/// - Light refresh starts stay within `per_window(W, refresh_ms) + 1` even
///   when a new booking advances a read. A full cycle starts at most once per
///   `full_spacing_ms`. With the deadman renewals they must
///   leave every configured budget dimension they are charged to its
///   standing reserve (`binance_request_load::standing_reserve`: the
///   bounded protective continuation and the command connection's cancels,
///   identity checks and setup); a cycle that waits for budget runs past
///   `maximum_cycle_ms` and is abandoned.
/// - The same load, at the venue's documented per-endpoint costs, leaves the
///   Binance USD-M request-weight pool the same reserve (`binance_request_load::check`):
///   the configured budget charges every read the same `query` cost, the
///   venue does not.
/// The one network timing contract (closeout contract §3.3), derived from
/// the configured admission, health and cycle bounds, the venue's routes and
/// the request budget's official limits; nothing about it is configured.
///
/// - A request's network share of its admission bound (`network_timeout_ms`).
/// - The light refresh period `r` and the ping interval `p` share one slack:
///   a deadman renewal admitted late in a refresh period completes within
///   health only if `r + p ≤ S = health_ttl_ms − 2 × maximum_cycle_ms −
///   2 × maximum_admission_ms − 1` (`validate_execution_timing`). Of the
///   splits, the one spending the least of the official budgets is taken:
///   a refresh every `r` uses `a / r` of the weight pool most loaded by it
///   (`a` = its cost × window / allowance), the pings on all `links` use
///   `b / p` of the WebSocket message window, and `a / r + b / p` with
///   `r + p = S` is least at `p = S √b / (√a + √b)`. The ping stays below
///   the recovery cycle (a recovery commit waits for a heartbeat), below
///   the feed health and within Binance's one-minute ping limit; its
///   message load must fit the message window.
/// - A connection is silent after one ping interval and one request
///   completion bound without a frame (`silence_timeout_ms = p + timeout`).
fn derive_network_timing(config: &mut ConfigFile) -> Result<()> {
    let admission = config.execution.maximum_admission_ms;
    config.timeout_ms = config.execution.network_timeout_ms()?;
    let recovery = &config.execution.recovery;
    let slack = recovery.health_ttl_ms
        .checked_sub(recovery.maximum_cycle_ms.checked_mul(2).ok_or("cycle overflow")?)
        .and_then(|rest| rest.checked_sub(admission.checked_mul(2)?))
        .and_then(|rest| rest.checked_sub(1))
        .filter(|rest| *rest >= 2)
        .ok_or_else(|| format!(
            "execution.recovery.health_ttl_ms ({}) leaves no light refresh or ping after \
             2 × maximum_cycle_ms ({}) + 2 × maximum_admission_ms ({admission})",
            recovery.health_ttl_ms, recovery.maximum_cycle_ms))?;
    let core = &config.core;
    let binding = &config.binding;
    let links = u64::try_from(binding.venue
        .public_websocket_routes(&binding.contract.identity.instrument)?.len())
        .map_err(|_| "route count overflow")?
        .checked_add(1).ok_or("route count overflow")?;
    let reserve = crate::binance_request_load::standing_reserve(core, &core.requests, 2)?;
    let pools = crate::binance_request_load::pools_from_limits(&core.requests.budget.limits, &reserve)?;
    if pools.is_empty() {
        return Err("no request-weight pool to size the light refresh on".into());
    }
    let light = crate::binance_request_load::cost(crate::binance_request_load::Work::Light);
    let mut a = 0.0_f64;
    for pool in &pools {
        let allowed = crate::binance_request_load::background_allowance(pool.capacity, pool.reserved);
        if allowed == 0 || pool.window_ms == 0 { return Err("no budget for light refresh".into()); }
        a = a.max(light as f64 * pool.window_ms as f64 / allowed as f64);
    }
    let messages = crate::broker::MessageWindow::local_limit(&core.requests)?;
    let b = links as f64 * messages.window_ms as f64 / messages.capacity as f64;
    let share = b.sqrt() / (a.sqrt() + b.sqrt());
    // At most floor(capacity / links) rounds fit in a rolling window.
    // Minimize the convex load on the feasible integer interval by comparing
    // the two neighbours of the continuous optimum.
    let rounds = messages.capacity / links;
    if rounds == 0 { return Err("WebSocket budget cannot probe every link".into()); }
    let lower = messages.window_ms.div_ceil(rounds);
    let upper = (slack - 1).min(recovery.maximum_cycle_ms.saturating_sub(1))
        .min(core.safety_policy.health_ttl_ms.saturating_sub(1))
        .min(BINANCE_MAXIMUM_PING_INTERVAL_MS);
    if lower > upper { return Err("no ping interval meets health and message limits".into()); }
    let target = slack as f64 * share;
    let left = (target.floor() as u64).clamp(lower, upper);
    let right = (target.ceil() as u64).clamp(lower, upper);
    let load = |p| a / (slack - p) as f64 + b / p as f64;
    let ping = if load(left) <= load(right) { left } else { right };
    config.execution.recovery.refresh_ms = slack - ping;
    config.ping_interval_ms = ping;
    config.silence_timeout_ms = ping.checked_add(config.timeout_ms).ok_or("silence overflow")?;
    Ok(())
}
/// The recovery cadence, derived from the configured health and cycle
/// bounds, the network timing and the request budget (closeout contract
/// §3.6: reconciliation is event-driven, its periodic floor follows its
/// evidence validity, never a configured period):
///
/// - light refreshes: `refresh_ms`, the longest period for which a deadman
///   renewal admitted late in it still completes within health
///   (`health_ttl_ms − 2 × maximum_cycle_ms − ping − 2 × admission − 1`,
///   the timing rule of `validate_execution_timing`);
/// - full cycles due `full_valid_ms − health_ttl_ms` after the last clean
///   one (the last light refresh before it grants its whole health);
/// - full cycles spaced by the shortest period whose load passes every
///   request-budget check: the load falls as the spacing grows, so the
///   shortest passing spacing is found by bisection.
pub(super) fn derive_recovery_cadence(config: &mut ConfigFile) -> Result<()> {
    derive_network_timing(config)?;
    let recovery = &mut config.execution.recovery;
    let light = &mut recovery.light;
    light.full_refresh_ms = light.full_valid_ms.checked_sub(recovery.health_ttl_ms)
        .filter(|due| *due > 0)
        .ok_or("execution.recovery.light.full_valid_ms must exceed recovery.health_ttl_ms")?;
    let lower = recovery.refresh_ms.max(recovery.maximum_cycle_ms).saturating_add(1);
    let upper = light.full_refresh_ms;
    let fits = |config: &mut ConfigFile, spacing: u64| -> Result<()> {
        config.execution.recovery.light.full_spacing_ms = spacing;
        config.execution.recovery.validate()?;
        validate_execution_timing(config)
    };
    if lower > upper {
        return Err(format!(
            "execution.recovery: full cycles cannot be spaced above the light refresh and \
             cycle bounds ({lower} ms) and below their due time ({upper} ms)"));
    }
    fits(config, upper)?;
    let (mut low, mut high) = (lower, upper);
    while low < high {
        let middle = low + (high - low) / 2;
        if fits(config, middle).is_ok() { high = middle } else { low = middle + 1 }
    }
    config.execution.recovery.light.full_spacing_ms = high;
    Ok(())
}
fn validate_execution_timing(config: &ConfigFile) -> Result<()> {
    let execution = &config.execution;
    let admission = execution.maximum_admission_ms;
    let timeout = config.timeout_ms;
    if admission < timeout {
        return Err(format!(
            "execution.maximum_admission_ms ({admission}) is below timeout_ms ({timeout}): a \
             request may still be in flight after its admission bound"
        ));
    }
    let lease = execution.lease_ms;
    if lease <= admission.saturating_mul(3) {
        return Err(format!(
            "execution.lease_ms ({lease}) must exceed 3 × execution.maximum_admission_ms \
             ({admission})"
        ));
    }
    let recovery = &execution.recovery;
    let ttl = recovery.health_ttl_ms;
    if admission >= ttl {
        return Err(format!(
            "execution.maximum_admission_ms ({admission}) is not below \
             execution.recovery.health_ttl_ms ({ttl}): no deadman renewal could complete \
             within account health"
        ));
    }
    let ping = config.ping_interval_ms;
    if ping >= ttl {
        return Err(format!(
            "ping_interval_ms ({ping}) is not below execution.recovery.health_ttl_ms ({ttl}): \
             on a quiet private connection the heartbeat is older than the transport health"
        ));
    }
    let cycle = recovery.maximum_cycle_ms;
    if cycle <= ping {
        return Err(format!(
            "execution.recovery.maximum_cycle_ms ({cycle}) is not above ping_interval_ms ({ping}): \
             a recovery commit waits for a private heartbeat after its account reads"
        ));
    }
    let needed = recovery
        .refresh_ms
        .saturating_add(recovery.maximum_cycle_ms.saturating_mul(2))
        .saturating_add(ping)
        .saturating_add(admission.saturating_mul(2));
    if needed >= ttl {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({ttl}) must exceed recovery.refresh_ms ({}) + \
             2 × recovery.maximum_cycle_ms ({}) + ping_interval_ms ({ping}) + 2 × \
             execution.maximum_admission_ms ({admission}) = {needed}: otherwise health expires \
             before a deadman renewal admitted late in a refresh period completes",
            recovery.refresh_ms, recovery.maximum_cycle_ms
        ));
    }
    let core = &config.core;
    // Every stream request of an execution run is admitted through the
    // request budget (`stream::run`, `broker::permit`): without
    // a cost, each connection fails at its first permit.
    use mm_core::service::Kind;
    // The active adapter is Binance USD-M; these are the stream request
    // classes charged to the core admission budget.
    let stream_kinds = [
        Kind::WsConnect,
        Kind::WsMessage,
        Kind::PublicRead,
        Kind::ListenKey,
    ];
    for kind in stream_kinds {
        if !core.requests.command_costs.contains_key(kind.cost_key()) {
            return Err(format!(
                "missing {} request costs: every stream connection of an execution run is \
                 admitted through core.requests.command_costs",
                kind.cost_key()
            ));
        }
    }
    let interval = core.safety_policy.renewal_interval_ms();
    // Startup checks the minimum scope of one prospective order per side.
    // Recovery and the driver recalculate it from the recovered obligations.
    let reserve = crate::binance_request_load::standing_reserve(core, &core.requests, 2)?;
    crate::binance_request_load::check_ws_light(recovery, &core.requests.budget.limits, &reserve)?;
    use crate::binance_request_load::{Work, per_window, reads, recovery_work, work_cost_with_floor};
    let query_costs = core
        .requests
        .command_costs
        .get("query")
        .ok_or("missing query request costs")?;
    let deadman_costs = core.requests.command_costs.get(Kind::Deadman.cost_key())
        .ok_or("missing deadman request costs")?;
    for (dimension, limit) in &core.requests.budget.limits {
        let query = query_costs.get(dimension).copied().unwrap_or(0);
        let mut parts = Vec::new();
        let mut read_cost = 0u64;
        for (work, period) in recovery_work(recovery) {
            let count = crate::binance_request_load::scheduled_starts(work, limit.window_ms, period)?;
            let queries = reads(work).len() as u64;
            let each = if dimension.starts_with("x-mbx-used-weight-") {
                work_cost_with_floor(work, query)
            } else {
                query.checked_mul(queries).ok_or("recovery request cost overflow")?
            };
            let cost = each
                .checked_mul(count)
                .ok_or("recovery cycle cost overflow")?;
            read_cost = read_cost.checked_add(cost).ok_or("recovery load overflow")?;
            parts.push(format!("{count} {work:?} cycles of at least {queries} queries ({cost})"));
        }
        let renewals = per_window(limit.window_ms, interval)?;
        let mut deadman_each = deadman_costs.get(dimension).copied().unwrap_or(0);
        if dimension.starts_with("x-mbx-used-weight-") {
            deadman_each = work_cost_with_floor(Work::Deadman, deadman_each);
        }
        let deadman = deadman_each
            .checked_mul(renewals)
            .ok_or("deadman cost overflow")?;
        let load = read_cost.checked_add(deadman).ok_or("total request load overflow")?;
        let reserved = reserve.get(dimension).copied().unwrap_or(0);
        let allowed = crate::binance_request_load::background_allowance(limit.capacity, reserved);
        if load > allowed {
            return Err(format!(
                "execution.recovery.refresh_ms ({}) against budget {dimension} ({} per {} ms): \
                 {} and {renewals} deadman renewals ({deadman}) take {load}, more than the \
                 {allowed} left after the standing reserve ({reserved})",
                recovery.refresh_ms,
                limit.capacity,
                limit.window_ms,
                parts.join(", ")
            ));
        }
    }
    Ok(())
}

impl ConfigFile {
    /// Shared by offline release activation and the claimed writer before recovery.
    pub fn inspect_resume(&self) -> Result<()> {
        self.resume_inputs().map(|_| ())
    }

    pub(super) fn resume_inputs(&self) -> Result<(mm_core::fencing::Lease, Option<mm_core::control::model::Watermark>)> {
        let lease = mm_core::fencing::Authority::open(&self.execution.authority, self.maximum_record_bytes)?
            .inspect()?;
        if lease.epoch != self.execution.clock_epoch {
            return Err("authority epoch differs from the configured clock".into());
        }
        let marker = handback_cut(self)?;
        let state = Engine::inspect_resume_state(
            &self.core_wal,
            self.maximum_record_bytes,
            self.wal_tail_policy,
            marker.as_ref(),
        )?;
        self.binding.check_state(&state)?;
        if !self.execution.emergency_only {
            // Until the primary owns the successor term, the handback
            // must remain on disk, even after a partial restart.
            let root = state_dir(self);
            for name in ["handback.pending", "emergency/core.wal"] {
                match std::fs::symlink_metadata(root.join(name)) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("inspect {name}: {e}")),
                    Ok(_) => return Err(format!("unfinished watchdog takeover: {name}")),
                }
            }
            if lease.term != 0 && lease.owner != self.execution.owner
                && (lease.owner != format!("{}/watchdog", self.execution.owner) || marker.is_none())
            {
                return Err("primary lease requires verified watchdog handback".into());
            }
            if mm_core::joint::controller::fingerprint(&state.config.mandate)?
                != mm_core::joint::controller::fingerprint(&self.core.mandate)?
            {
                return Err("configured mandate differs from the recovered ledger".into());
            }
            if state.service_identity.as_ref().is_none_or(|id| id.source_commit != crate::SOURCE_COMMIT)
                && !state.certified_stop() && !state.awaiting_identity_after_stop() && marker.is_none()
            {
                return Err("stop the previous Trader cleanly before changing the executable".into());
            }
        }
        Ok((lease, marker))
    }

    /// (soft, reserved) distances below `maximum_core_wal_bytes`.
    pub fn core_wal_reserves(&self) -> (u64, u64) {
        (self.maximum_core_wal_bytes / 8, self.maximum_core_wal_bytes / 16)
    }
    /// The stream worker's liveness bounds from this configuration.
    pub fn stream_tuning(&self) -> stream::Tuning {
        stream::Tuning {
            control_interval: Duration::from_millis(self.execution.scheduling.control_ms()),
            ping_interval: Duration::from_millis(self.ping_interval_ms),
            silence_timeout: Duration::from_millis(self.silence_timeout_ms),
        }
    }
    /// Named usage counters must match their exchange windows.
    fn validate_counter_windows(&self) -> Result<()> {
        for (name, limit) in &self.core.requests.budget.limits {
            if name.starts_with("x-mbx-")
                && crate::rest::counter_window_ms(name) != Some(limit.window_ms)
            {
                return Err(format!(
                    "request budget dimension {name} must have its header's window"
                ));
            }
        }
        Ok(())
    }
    /// Feed health TTL against the longest normal gap between public frames.
    fn validate_liveness(&self) -> Result<()> {
        let ping = self.ping_interval_ms;
        let silence = self.silence_timeout_ms;
        let ttl = self.core.safety_policy.health_ttl_ms;
        if ping == 0 {
            return Err("ping_interval_ms must be positive".into());
        }
        if silence <= ping {
            return Err(format!(
                "silence_timeout_ms ({silence}) must exceed ping_interval_ms ({ping}): \
                 a pong must be able to arrive before the connection is declared dead"
            ));
        }
        if ping > BINANCE_MAXIMUM_PING_INTERVAL_MS {
            return Err(format!(
                "ping_interval_ms ({ping}) exceeds the Binance limit of \
                 {BINANCE_MAXIMUM_PING_INTERVAL_MS} ms between pings"
            ));
        }
        if ttl <= ping {
            return Err(format!(
                "core.safety_policy.health_ttl_ms ({ttl}) must exceed ping_interval_ms \
                 ({ping}): on a quiet market the pong is the only proof the book is live"
            ));
        }
        // The feed health must outlast the Mark stream's continuity bound,
        // or a stream on time would read as dead between publications.
        let continuity = mm_core::facts::MARK_CONTINUITY_NS / 1_000_000;
        if ttl < continuity {
            return Err(format!(
                "core.safety_policy.health_ttl_ms ({ttl}) is below the Mark stream's \
                 continuity bound ({continuity} ms)"
            ));
        }
        Ok(())
    }
    pub fn validate_execution_start(&self) -> Result<()> {
        self.validate()?;
        self.validate_execution_scope()?;
        mm_core::engine::State::new(self.core.clone())?;
        Ok(())
    }

    pub(super) fn validate_execution_scope(&self) -> Result<()> {
        let scope = release_scope()?;
        if self.binding.contract.identity.instrument != scope.symbol
            || self.binding.contract.account_policy.leverage != scope.leverage
        {
            return Err("instrument or leverage differs from release authorization".into());
        }
        if self.execution.emergency_only
            || self.control_socket.is_none()
            || self.core.mandate.operating.is_none()
        {
            return Err("execution requires a primary sender, private evidence, a control socket, a runlog and an operating mandate".into());
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_protection()?;
        if self.execution.emergency_only {
            return Ok(());
        }
        self.model_lifecycle.as_ref()
            .ok_or("execution that may quote requires the economic model lifecycle")?
            .validate()?;
        self.public_learning.as_ref()
            .ok_or("model lifecycle requires the public learning policy")?
            .spec(&self.core.contract.limits)?;
        Ok(())
    }

    /// Used before the watchdog claims a term and again on its emergency
    /// ledger. No estimator is started and no ordinary quote is authorized.
    pub(crate) fn validate_protection(&self) -> Result<()> {
        self.binding.validate()?;
        self.validate_liveness()?;
        self.validate_counter_windows()?;
        self.core.requests.budget.validate_throttle()?;
        let (soft, _) = self.core_wal_reserves();
        // The wal_budget halt latches one maximum record before the watermark;
        // without that room the service would start halted.
        let segment = self.core_wal_segment_bytes;
        if segment <= mm_core::journal::SEGMENT_OVERHEAD {
            return Err("WAL segment size below one record".into());
        }
        if soft > 0 && (self.maximum_record_bytes as u64).saturating_add(mm_core::journal::SEGMENT_OVERHEAD)
            > self.maximum_core_wal_bytes - soft
        {
            return Err("core WAL soft watermark leaves no room for one record".into());
        }
        let policy = checkpoint_policy(self);
        policy.validate()?;
        // Segment zero, the oldest retained cut and the active segment.
        let resident = (policy.retained as u64)
            .saturating_mul(policy.every_bytes)
            .saturating_add(segment.saturating_mul(3))
            .saturating_add(policy.resident_bytes());
        if resident > self.maximum_core_wal_bytes - soft {
            return Err(format!(
                "core WAL checkpoints keep up to {resident} bytes in place, above the soft watermark of {} bytes",
                self.maximum_core_wal_bytes - soft
            ));
        }
        // A service that can hold orders must be able to leave; refuse to
        // start rather than discover the missing capability in an emergency.
        let execution = &self.execution;
        self.core.contract.validate_safe_exit()?;
        deadman_request_load(&self.core)?;
        let authorized = release_scope()?.safety_policy.health_ttl_ms;
        if execution.recovery.health_ttl_ms > authorized.min(self.core.safety_policy.health_ttl_ms) {
            return Err("recovery health exceeds authorized safety lifetime".into());
        }
        execution.recovery.validate()?;
        validate_execution_timing(self)?;
        if self.core.contract != self.binding.contract
            || self.maximum_record_bytes == 0
            || self.timeout_ms == 0
            || self.maximum_core_wal_bytes < self.maximum_record_bytes as u64
            || self.stop_file == self.core_wal
        {
            return Err("invalid service identity/resources/paths".into());
        }
        self.runlog.validate()?;
        if [&self.core_wal, &self.stop_file]
            .iter()
            .any(|p| p.starts_with(&self.runlog.directory))
        {
            return Err("run log directory must not contain WAL or stop paths".into());
        }
        Ok(())
    }
}
