//! Bind the exclusive writer to persisted usage. Only unknown overlapping
//! windows start exhausted. Each dimension reopens at its own boundary.
use crate::{Result, binance_request_load::STREAM_CONNECT_POOL};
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
    // A restart can have no provisioning reads. Missing evidence grants no credit.
    pub readings: Vec<Reading>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reading {
    pub requested_ms: u64,
    pub received_ms: u64,
    pub counts: std::collections::BTreeMap<String, u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proof {
    pub version: u64,
    pub started: TimeRange,
    pub exclusive_since_ms: u64,
    pub upper_counters: Vec<CounterSnapshot>,
}
impl Proof {
    /// The accounting range already includes clock uncertainty, admission
    /// and network time. Open only the windows touched by this request.
    pub(crate) fn ensure_windows(&self, engine: &mut Engine, time: TimeRange) -> Result<()> {
        if engine.state().requests.budget.needs_exclusive_windows(time, self.exclusive_since_ms)? {
            engine.apply(Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms: self.exclusive_since_ms,
                proof_hash: mm_core::joint::controller::fingerprint(self)?,
            })?;
        }
        Ok(())
    }
}

pub fn prepare(
    engine: &Engine,
    policy: &Policy,
    time: TimeRange,
) -> Result<Proof> {
    let budget = &engine.state().requests.budget;
    if time.lower_ms > time.upper_ms {
        return Err("invalid bootstrap time/drain bound".into());
    }
    let scopes: BTreeSet<_> = policy.exclusive_scopes.iter().cloned().collect();
    if scopes.len() != policy.exclusive_scopes.len()
        || scopes != budget.limits.keys().cloned().collect()
    {
        return Err("bootstrap requires exclusive ownership of every request scope".into());
    }
    // Ownership spans clean restarts. All requests by this deployment
    // were charged to every possible window before dispatch. An earlier
    // WAL cut proves exclusivity for windows beginning after its entire
    // accounting range, even if the process slept through a reset.
    if policy.readings.iter().any(|r| r.requested_ms == 0 || r.requested_ms > r.received_ms
        || r.received_ms > time.upper_ms || r.counts.keys().any(|key| !scopes.contains(key))) {
        return Err("invalid provisioning counter time or scope".into());
    }
    let mut exclusive_since_ms = time.upper_ms.saturating_add(1);
    let cut = budget.latest_server_lower_ms;
    let drained = cut.checked_add(mm_core::request_budget::MAXIMUM_ACCOUNTING_RANGE_MS)
        .and_then(|ms| ms.checked_add(1)).filter(|_| cut != 0);
    if budget.last_serial != 0 && let Some(since) = drained {
        exclusive_since_ms = exclusive_since_ms.min(since);
    }
    if let Some(last) = policy.readings.iter().map(|r| r.received_ms).max()
        && last <= time.upper_ms
    {
        exclusive_since_ms = exclusive_since_ms.min(last.saturating_add(crate::rest::BINANCE_RECV_WINDOW_MS).saturating_add(1));
    }
    let mut counters = Vec::new();
    for (dimension, limit) in &budget.limits {
        for start in budget.window_starts(dimension, time)? {
            // Existing WAL buckets include reservations and actual debits.
            // Reassert only their observed component. Provisioning counts
            // already include the GETs, handshake and session.status.
            let windows = budget.usage.get(dimension);
            let persisted = windows.and_then(|buckets| buckets.get(&start));
            let mut observed = persisted.map(|usage| usage.observed);
            // Stream handshakes have no REST/ws-fapi counter. A certified
            // predecessor's cut (or this WAL) covers every possible debit,
            // including requests straddling a boundary. A known window at
            // the cut proves ownership before the next reset. Without that
            // evidence, even a future bucket must be beyond the drain bound.
            // Provisioning never opens a market or user-data stream.
            if dimension == STREAM_CONNECT_POOL && observed.is_none() && cut != 0 && start > cut {
                let previous = cut / limit.window_ms * limit.window_ms;
                if windows.is_some_and(|buckets| buckets.contains_key(&previous))
                    || drained.is_some_and(|since| start >= since)
                {
                    observed = Some(0);
                }
            }
            // Inclusive observations merge by maximum, including when
            // a fresh provisioning response advances a WAL counter.
            for reading in &policy.readings {
                let Some(&used) = reading.counts.get(dimension) else { continue };
                let uncertainty = crate::rest::BINANCE_RECV_WINDOW_MS;
                if reading.requested_ms.saturating_sub(uncertainty) >= start
                    && reading.received_ms.saturating_add(uncertainty) < start.saturating_add(limit.window_ms)
                    && crate::rest::counter_window_ms(dimension) == Some(limit.window_ms)
                {
                    observed = Some(observed.map_or(used, |prior| prior.max(used)));
                }
            }
            if let Some(used) = observed {
                counters.push(CounterSnapshot { dimension: dimension.clone(), window_start_ms: start, used });
            }
        }
    }
    Ok(Proof {
        version: budget.version,
        started: time,
        // AccountingTimePolicy already includes admission and transport.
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
