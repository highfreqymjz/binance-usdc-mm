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
        matches!(self.status, FeedStatus::Healthy) && self.valid_until_ns.is_some_and(|v| now < v)
    }

    pub fn is_usable(&self, now: u64) -> bool {
        matches!(self.status, FeedStatus::Healthy | FeedStatus::Stale)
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
    /// True only when every feed the controller depends on is healthy.
    pub fn all_healthy(&self, now: u64) -> bool {
        self.book.is_healthy(now)
            && self.trade.is_healthy(now)
            && self.reference.is_healthy(now)
            && self.private.is_healthy(now)
            && self.account.is_healthy(now)
            && self.model.is_healthy(now)
    }

    /// True when feeds required for new risk (book, private, account) are usable.
    pub fn risk_usable(&self, now: u64) -> bool {
        self.book.is_usable(now) && self.private.is_usable(now) && self.account.is_usable(now)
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
