//! Multi-dimensional feed health. Replaces the single Book.invalid flag with
//! independent health per data source: book, public trade, mark/reference,
//! private execution, account, and model observation. A degraded feed does not
//! automatically invalidate unrelated feeds; each consumer decides whether the
//! feed it depends on is sufficient for its decisions.
use serde::{Deserialize, Serialize};

/// Status of an individual data feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FeedStatus {
    /// Feed is receiving valid, fresh data.
    Healthy,
    /// Feed has not received data within its freshness window but may recover.
    Stale,
    /// Feed has detected a protocol/sequence error and requires resubscription.
    Invalid,
    /// Feed has never been established or has been torn down.
    #[default]
    Missing,
}

/// Health of a single feed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FeedHealth {
    pub status: FeedStatus,
    pub reason: Option<String>,
    /// Last successful receive time (monotonic ns).
    pub last_receive_ns: Option<u64>,
    /// Time after which the feed is considered stale (monotonic ns).
    pub valid_until_ns: Option<u64>,
}

impl FeedHealth {
    pub fn healthy() -> Self {
        Self {
            status: FeedStatus::Healthy,
            reason: None,
            last_receive_ns: None,
            valid_until_ns: None,
        }
    }

    pub fn stale(reason: impl Into<String>, last_receive_ns: u64, valid_until_ns: u64) -> Self {
        Self {
            status: FeedStatus::Stale,
            reason: Some(reason.into()),
            last_receive_ns: Some(last_receive_ns),
            valid_until_ns: Some(valid_until_ns),
        }
    }

    pub fn invalid(reason: impl Into<String>) -> Self {
        Self {
            status: FeedStatus::Invalid,
            reason: Some(reason.into()),
            last_receive_ns: None,
            valid_until_ns: None,
        }
    }

    pub fn missing() -> Self {
        Self {
            status: FeedStatus::Missing,
            reason: None,
            last_receive_ns: None,
            valid_until_ns: None,
        }
    }

    pub fn is_healthy(&self, now: u64) -> bool {
        matches!(self.status, FeedStatus::Healthy) && self.is_usable(now)
    }

    pub fn is_usable(&self, now: u64) -> bool {
        matches!(self.status, FeedStatus::Healthy | FeedStatus::Stale)
            && self.last_receive_ns.is_some_and(|at| at <= now)
            && self.valid_until_ns.is_some_and(|v| now < v)
    }
}

/// Independent health of every feed the system depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SystemHealth {
    pub book: FeedHealth,
    pub trade: FeedHealth,
    pub reference: FeedHealth,
    pub private: FeedHealth,
    pub account: FeedHealth,
    pub model: FeedHealth,
}

impl SystemHealth {
    /// First unavailable feed required for new risk, at the authorization cut.
    pub fn risk_blocker(&self, now: u64) -> Option<(&'static str, &FeedHealth)> {
        [("book", &self.book), ("private", &self.private), ("account", &self.account)]
            .into_iter().find(|(_, feed)| !feed.is_usable(now))
    }

    /// Returns the first feed that is not healthy, if any.
    pub fn degraded(&self, now: u64) -> Option<(&'static str, &FeedHealth)> {
        for (name, health) in [
            ("book", &self.book),
            ("trade", &self.trade),
            ("reference", &self.reference),
            ("private", &self.private),
            ("account", &self.account),
            ("model", &self.model),
        ] {
            if !health.is_healthy(now) {
                return Some((name, health));
            }
        }
        None
    }
}

/// Freshness of evidence received at `at`: healthy until `deadline`, or
/// `ttl_ns` after receipt, then stale. The one derivation shared by the
/// session's health refresh and the kernel's per-frame refresh.
pub fn received(
    at: Option<u64>,
    deadline: Option<u64>,
    ttl_ns: u64,
    now_ns: u64,
) -> crate::Result<FeedHealth> {
    let Some(at) = at else {
        return Ok(FeedHealth::missing());
    };
    if at > now_ns {
        return Err("health evidence from future".into());
    }
    let until = match deadline {
        Some(until) => until,
        None => at.checked_add(ttl_ns).ok_or("health deadline overflow")?,
    };
    let fresh = now_ns < until;
    Ok(FeedHealth {
        status: if fresh {
            FeedStatus::Healthy
        } else {
            FeedStatus::Stale
        },
        reason: (!fresh).then(|| "evidence freshness expired".into()),
        last_receive_ns: Some(at),
        valid_until_ns: Some(until),
    })
}

impl FeedHealth {
    /// The same evidence judged at `now_ns`: only Healthy/Stale move.
    pub fn at(&self, now_ns: u64) -> FeedHealth {
        match (self.status, self.last_receive_ns, self.valid_until_ns) {
            (FeedStatus::Healthy | FeedStatus::Stale, Some(at), Some(until)) if at <= now_ns => {
                let fresh = now_ns < until;
                FeedHealth {
                    status: if fresh {
                        FeedStatus::Healthy
                    } else {
                        FeedStatus::Stale
                    },
                    reason: (!fresh).then(|| "evidence freshness expired".into()),
                    last_receive_ns: Some(at),
                    valid_until_ns: Some(until),
                }
            }
            _ => self.clone(),
        }
    }
}

/// Book, trade and reference feeds from committed public facts, with the
/// depth connection proven alive at `depth_transport_ns`.
pub fn public(
    state: &crate::engine::State,
    depth_transport_ns: u64,
    ttl_ns: u64,
    now_ns: u64,
) -> crate::Result<(FeedHealth, FeedHealth, FeedHealth)> {
    let book = if let Some(reason) = &state.book.invalid {
        FeedHealth::invalid(reason.clone())
    } else if let Some(reason) = state
        .public_sources
        .get("public/depth")
        .and_then(|s| s.gap.as_ref())
    {
        FeedHealth::invalid(format!("{reason:?}"))
    } else {
        // A valid book stays current while the connection that carries it is
        // proven alive: a quiet market is not a stale book.
        received(
            Some(state.book.receive_ns.max(depth_transport_ns)),
            None,
            ttl_ns,
            now_ns,
        )?
    };
    let trade = received(
        state.last_public_trade.as_ref().map(|t| t.receive_ns),
        None,
        ttl_ns,
        now_ns,
    )?;
    let reference = received(
        state
            .reference_price
            .as_ref()
            .zip(state.official_mark.as_ref())
            .map(|(r, m)| r.receive_ns.min(m.receive_ns)),
        None,
        ttl_ns,
        now_ns,
    )?;
    Ok((book, trade, reference))
}

pub fn account(
    state: &crate::engine::State,
    ttl_ns: u64,
    now_ns: u64,
) -> crate::Result<FeedHealth> {
    received(
        state.health.as_ref().map(|h| h.observed_ns),
        state.health.as_ref().map(|h| h.valid_until_ns),
        ttl_ns,
        now_ns,
    )
}

pub fn model(state: &crate::engine::State, ttl_ns: u64, now_ns: u64) -> crate::Result<FeedHealth> {
    if let Some(reason) = state
        .model_fault
        .as_ref()
        .or(state.model_unavailable.as_ref())
    {
        return Ok(FeedHealth::invalid(reason.clone()));
    }
    if let Some(reason) = state.market.as_ref().and_then(|market| market.degraded.as_ref()) {
        return Ok(FeedHealth::invalid(reason.clone()));
    }
    // The review time `review_at_ns` only asks the learner to re-read the
    // evidence (final design §6.2); it does not end an installed model.
    received(
        state.market.as_ref().and_then(|market| market.last_trade_receive_ns.or(state.model_since_ns)),
        state.model.as_ref().map(|_| u64::MAX),
        ttl_ns,
        now_ns,
    )
}

/// The kernel's refresh after a frame from a public connection:
/// only the depth route renews book transport evidence. Public feeds,
/// account and model are derived from committed
/// facts exactly as the session derives them; the private feed, which rests
/// on session transport state, keeps its evidence and is re-judged at
/// `now_ns`. None leaves health as it is (none yet, or a derivation error);
/// the session logs `HealthSystem` whenever its own derivation differs.
pub fn after_public_frame(
    state: &crate::engine::State,
    source: &str,
    receive_ns: u64,
    now_ns: u64,
) -> Option<SystemHealth> {
    let previous = state.system_health.as_ref()?;
    let ttl = state
        .config
        .safety_policy
        .health_ttl_ms
        .checked_mul(1_000_000)?;
    let depth_transport_ns = if renews_depth(source)
    {
        receive_ns
    } else {
        previous.book.last_receive_ns.unwrap_or(0)
    };
    let (book, trade, reference) = public(state, depth_transport_ns, ttl, now_ns).ok()?;
    Some(SystemHealth {
        book,
        trade,
        reference,
        private: previous.private.at(now_ns),
        account: account(state, ttl, now_ns).ok()?,
        model: model(state, ttl, now_ns).ok()?,
    })
}


pub fn renews_depth(source: &str) -> bool {
    source == crate::input::PublicStream::DepthDelta.source()
}

#[test]
fn fast_quotes_cannot_renew_a_silent_depth_route() {
    use crate::input::PublicStream::*;
    for stream in [DepthDelta, DepthSnapshot] { assert!(renews_depth(stream.source())); }
    for stream in [BookTicker, Mark, AggregateTrade] { assert!(!renews_depth(stream.source())); }
}
