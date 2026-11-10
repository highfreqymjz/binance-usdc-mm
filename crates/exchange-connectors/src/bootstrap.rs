//! Conservative rate-budget startup. Never fabricates a zero server counter.
//! Exclusive request scopes are an explicit deployment requirement. The full
//! current windows are charged and drained before normal service requests.
use crate::Result;
use mm_core::{
    engine::{Engine, Event},
    request_budget::{CounterSnapshot, TimeRange},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub exclusive_scopes: Vec<String>,
    pub transport_drain_ms: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proof {
    pub version: u64,
    pub started: TimeRange,
    pub not_before_ms: u64,
    pub exclusive_since_ms: u64,
    pub upper_counters: Vec<CounterSnapshot>,
}
pub fn prepare(engine: &Engine, policy: &Policy, time: TimeRange) -> Result<Proof> {
    let budget = &engine.state().requests.budget;
    if time.lower_ms > time.upper_ms || policy.transport_drain_ms == 0 {
        return Err("invalid bootstrap time/drain bound".into());
    }
    let scopes: BTreeSet<_> = policy.exclusive_scopes.iter().cloned().collect();
    if scopes.len() != policy.exclusive_scopes.len()
        || scopes != budget.limits.keys().cloned().collect()
    {
        return Err("bootstrap requires exclusive ownership of every request scope".into());
    }
    let mut counters = Vec::new();
    let mut until = time.upper_ms;
    for (dimension, limit) in &budget.limits {
        let first = time.lower_ms / limit.window_ms;
        let last = time.upper_ms / limit.window_ms;
        if last - first >= budget.maximum_windows as u64 {
            return Err("bootstrap uncertainty exceeds window capacity".into());
        }
        for window in first..=last {
            let start = window
                .checked_mul(limit.window_ms)
                .ok_or("bootstrap window overflow")?;
            let end = start
                .checked_add(limit.window_ms)
                .ok_or("bootstrap window overflow")?;
            until = until.max(end);
            counters.push(CounterSnapshot {
                dimension: dimension.clone(),
                window_start_ms: start,
                used: limit.capacity,
            });
        }
    }
    for rule in budget.token_buckets.values() {
        if rule.refill_tokens == 0 || rule.refill_period_ms == 0 {
            return Err("invalid replenishing request budget".into());
        }
        let numerator = u128::from(rule.capacity) * u128::from(rule.refill_period_ms);
        let refill = (numerator / u128::from(rule.refill_tokens))
            + u128::from(numerator % u128::from(rule.refill_tokens) != 0);
        let refill = u64::try_from(refill).map_err(|_| "token refill horizon overflow")?;
        until = until.max(
            time.upper_ms
                .checked_add(refill)
                .ok_or("token quiet horizon overflow")?,
        );
    }
    until = until
        .checked_add(policy.transport_drain_ms)
        .ok_or("bootstrap drain overflow")?;
    let exclusive_since_ms = until;
    for limit in budget.limits.values() {
        let next = exclusive_since_ms
            .checked_add(limit.window_ms - 1)
            .map(|v| v / limit.window_ms)
            .and_then(|v| v.checked_mul(limit.window_ms))
            .ok_or("bootstrap alignment overflow")?;
        until = until.max(next);
    }
    Ok(Proof {
        version: budget.version,
        started: time,
        not_before_ms: until,
        exclusive_since_ms,
        upper_counters: counters,
    })
}
pub fn commit(engine: &mut Engine, proof: &Proof) -> Result<()> {
    if engine.state().requests.budget.version != proof.version {
        return Err("bootstrap rules changed".into());
    }
    engine.apply(Event::RequestCounters {
        time: proof.started,
        counters: proof.upper_counters.clone(),
    })?;
    Ok(())
}
pub fn ready(proof: &Proof, time: TimeRange) -> bool {
    time.lower_ms >= proof.not_before_ms
}
