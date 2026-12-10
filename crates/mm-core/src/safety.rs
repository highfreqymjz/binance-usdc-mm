//! Strategy-independent execution interlocks. All times are local monotonic
//! milliseconds in one process epoch. Restart invalidates every health permit.
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub provenance: String,
    pub health_ttl_ms: u64,
    pub countdown_ms: u64,
    pub delivery_budget_ms: u64,
    /// How often the deadman is renewed: a renewal is due this long after
    /// the previous attempt, confirmed or lost. Absent: `default_interval_ms`.
    /// It must leave `RENEWALS_MAY_BE_LOST` consecutive lost renewals (each
    /// known lost only after its delivery budget) and one more delivered
    /// within the countdown of the last confirmed one:
    /// `interval + lost * max(interval, budget) + budget <= countdown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewal_interval_ms: Option<u64>,
}
/// Consecutive lost deadman renewals the renewal interval must absorb
/// before the venue's countdown can expire.
pub const RENEWALS_MAY_BE_LOST: u64 = 2;
impl Policy {
    pub fn validate(&self) -> Result<()> {
        if self.provenance.trim().is_empty()
            || self.health_ttl_ms == 0
            || self.delivery_budget_ms == 0
            || self.countdown_ms <= self.delivery_budget_ms
            || self.countdown_ms > i64::MAX as u64
        {
            return Err("invalid execution safety policy".into());
        }
        // The renewal after the last confirmed one (sent at 0) is due at one
        // interval. A lost one is known lost only when its delivery budget
        // has run out, so each loss delays the next attempt by the longer
        // of the interval and the budget: the last that may still save the
        // countdown is sent at interval + lost * max(interval, budget) and,
        // to be confirmed, is delivered within its budget. Confirmed by
        // then, it reached the venue before the countdown that the request
        // at 0 started (no earlier than 0) ran out.
        let interval = self.renewal_interval_ms();
        if interval == 0
            || interval
                .max(self.delivery_budget_ms)
                .checked_mul(RENEWALS_MAY_BE_LOST)
                .and_then(|t| t.checked_add(interval))
                .and_then(|t| t.checked_add(self.delivery_budget_ms))
                .is_none_or(|t| t > self.countdown_ms)
        {
            return Err(format!(
                "deadman renewal interval {interval} ms does not survive {RENEWALS_MAY_BE_LOST} \
                 lost renewals within the {} ms countdown",
                self.countdown_ms
            ));
        }
        Ok(())
    }
    /// The longest interval that survives `RENEWALS_MAY_BE_LOST` lost
    /// renewals: what the countdown leaves after one delivery budget,
    /// divided by one more than that, while that is at least the budget;
    /// otherwise each loss costs a whole budget and the first renewal has
    /// what the countdown leaves after one more budget than losses (0, and
    /// refused, when nothing is left).
    pub fn default_interval_ms(&self) -> u64 {
        let even =
            self.countdown_ms.saturating_sub(self.delivery_budget_ms) / (RENEWALS_MAY_BE_LOST + 1);
        if even >= self.delivery_budget_ms {
            even
        } else {
            self.countdown_ms.saturating_sub(
                self.delivery_budget_ms
                    .saturating_mul(RENEWALS_MAY_BE_LOST + 1),
            )
        }
    }
    pub fn renewal_interval_ms(&self) -> u64 {
        self.renewal_interval_ms
            .unwrap_or_else(|| self.default_interval_ms())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub observed_at_ms: u64,
    pub public_valid_until_ms: u64,
    pub private_valid_until_ms: u64,
    pub account_valid_until_ms: u64,
    pub transport_valid_until_ms: u64,
    pub book_epoch: u64,
    pub book_sequence: u64,
    pub mark: i64,
    pub rules_version: u64,
    /// Confirmed isolated resources in the ledger's money units; never future transfers.
    pub isolated_equity: i128,
    /// What that equity must cover: maintenance (isolated) or the margin
    /// requirement (cross) plus the safety exit liability of the held
    /// position on the observed book (`State::exit_liability`). None while
    /// the liability is not certifiable: the health is then not valid.
    pub maintenance_and_exit: Option<i128>,
    pub free_margin: i128,
}
impl Health {
    fn valid(&self, now: u64, policy: &Policy, rules: u64) -> bool {
        now >= self.observed_at_ms
            && now - self.observed_at_ms < policy.health_ttl_ms
            && [
                self.public_valid_until_ms,
                self.private_valid_until_ms,
                self.account_valid_until_ms,
                self.transport_valid_until_ms,
            ]
            .iter()
            .all(|t| now < *t)
            && self.book_epoch > 0
            && self.book_sequence > 0
            && self.mark > 0
            && self.rules_version == rules
            && self.isolated_equity >= 0
            && self.free_margin >= 0
            && self.maintenance_and_exit.is_some_and(|required| required >= 0 && self.isolated_equity >= required)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Renewal {
    pub generation: u64,
    pub requested_at_ms: u64,
    pub confirmed_at_ms: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Safety {
    pub policy: Policy,
    pub clock_ms: u64,
    pub health: Option<Health>,
    /// The latest renewal attempt: confirmed, in flight, or lost (never
    /// confirmed within its delivery budget).
    pub renewal: Option<Renewal>,
    /// The latest confirmed renewal; `armed` is measured from it, so a
    /// lost later attempt never shortens or extends the armed window.
    #[serde(deserialize_with = "Option::deserialize")]
    pub confirmed: Option<Renewal>,
    pub renewal_generation: u64,
    /// Loss already consumed cannot be replenished by a health tick or profits.
    pub consumed_loss: i128,
    pub emergency_reason: Option<String>,
}
impl Safety {
    pub fn new(policy: Policy) -> Result<Self> {
        policy.validate()?;
        Ok(Self {
            policy,
            clock_ms: 0,
            health: None,
            renewal: None,
            confirmed: None,
            renewal_generation: 0,
            consumed_loss: 0,
            emergency_reason: None,
        })
    }
    pub fn tick(&mut self, now: u64) -> Result<()> {
        if now < self.clock_ms {
            return Err("monotonic clock regression".into());
        }
        self.clock_ms = now;
        Ok(())
    }
    pub fn restart(&mut self) {
        // A different process may have a different monotonic origin.
        self.clock_ms = 0;
        self.health = None;
        self.renewal = None;
        self.confirmed = None;
    }
    pub fn healthy(&self, rules: u64) -> bool {
        self.emergency_reason.is_none()
            && self
                .health
                .as_ref()
                .is_some_and(|h| h.valid(self.clock_ms, &self.policy, rules))
    }
    /// An attempt that is unconfirmed and still inside its delivery budget:
    /// its acknowledgement may yet be accepted.
    pub fn renewal_in_flight(&self) -> bool {
        self.renewal_in_flight_at(self.clock_ms)
    }
    fn renewal_in_flight_at(&self, clock_ms: u64) -> bool {
        self.renewal.as_ref().is_some_and(|r| {
            r.confirmed_at_ms.is_none()
                && clock_ms.saturating_sub(r.requested_at_ms) < self.policy.delivery_budget_ms
        })
    }
    /// When the next renewal may be requested: right after an attempt in
    /// flight runs out of its delivery budget, else one interval after the
    /// latest attempt (confirmed or lost); now when there has been none.
    pub fn renewal_due_at_ms(&self) -> u64 {
        self.renewal_due_at_ms_at(self.clock_ms)
    }
    fn renewal_due_at_ms_at(&self, clock_ms: u64) -> u64 {
        match &self.renewal {
            None => clock_ms,
            Some(r) if self.renewal_in_flight_at(clock_ms) => r
                .requested_at_ms
                .saturating_add(self.policy.delivery_budget_ms),
            Some(r) => r
                .requested_at_ms
                .saturating_add(self.policy.renewal_interval_ms()),
        }
    }
    pub fn renewal_due(&self) -> bool {
        self.renewal_due_at(self.clock_ms)
    }
    fn renewal_due_at(&self, clock_ms: u64) -> bool {
        !self.renewal_in_flight_at(clock_ms) && clock_ms >= self.renewal_due_at_ms_at(clock_ms)
    }
    /// The deadman comes before any decision: its renewal is due, or it is
    /// not armed (`Engine::next_work`).
    pub fn renewal_needed(&self) -> bool {
        self.renewal_needed_at(self.clock_ms)
    }
    /// `renewal_needed` as it would read once ticked to `clock_ms`.
    pub fn renewal_needed_at(&self, clock_ms: u64) -> bool {
        self.renewal_due_at(clock_ms) || !self.armed_at(clock_ms)
    }
    pub fn request_renewal(&mut self, rules: u64) -> Result<u64> {
        if !self.healthy(rules) {
            return Err("unhealthy process cannot renew deadman".into());
        }
        // An attempt past its delivery budget can no longer be confirmed
        // (`confirm_renewal`), so it is lost and a new one may be sent. It
        // never counts as armed: if it did reach the venue, it only moved
        // the venue's countdown later than the one `armed` assumes.
        if self.renewal_in_flight() {
            return Err("deadman renewal in flight".into());
        }
        self.renewal_generation = self
            .renewal_generation
            .checked_add(1)
            .ok_or("deadman generation overflow")?;
        self.renewal = Some(Renewal {
            generation: self.renewal_generation,
            requested_at_ms: self.clock_ms,
            confirmed_at_ms: None,
        });
        Ok(self.renewal_generation)
    }
    pub fn confirm_renewal(&mut self, generation: u64, countdown_ms: u64) -> Result<()> {
        let r = self.renewal.as_mut().ok_or("unsolicited deadman ACK")?;
        if generation != r.generation
            || countdown_ms != self.policy.countdown_ms
            || self.clock_ms < r.requested_at_ms
            || self.clock_ms - r.requested_at_ms >= self.policy.delivery_budget_ms
        {
            return Err("stale or ambiguous deadman ACK".into());
        }
        if r.confirmed_at_ms.is_none() {
            r.confirmed_at_ms = Some(self.clock_ms);
        }
        self.confirmed = Some(r.clone());
        Ok(())
    }
    /// The venue's countdown, started no earlier than the request of the
    /// latest confirmed renewal, still has more than one delivery budget
    /// left.
    pub fn armed(&self) -> bool {
        self.armed_at(self.clock_ms)
    }
    fn armed_at(&self, clock_ms: u64) -> bool {
        self.confirmed.as_ref().is_some_and(|r| {
            r.confirmed_at_ms.is_some()
                && clock_ms >= r.requested_at_ms
                && clock_ms - r.requested_at_ms
                    < self.policy.countdown_ms - self.policy.delivery_budget_ms
        })
    }
    pub fn check_budget(&self, mandate: &crate::risk::RiskMandate) -> Result<()> {
        self.check_budget_with_loss(mandate, 0, 0)
    }
    pub(crate) fn check_budget_with_loss(
        &self,
        mandate: &crate::risk::RiskMandate,
        observed_loss: i128,
        contingent_loss: i128,
    ) -> Result<()> {
        let h = self.health.as_ref().ok_or("missing account risk evidence")?;
        let loss = self.consumed_loss.max(observed_loss)
            .checked_add(contingent_loss)
            .ok_or("loss reservation overflow")?;
        if loss > mandate.maximum_loss_product_atoms
            || h.free_margin < 0
            || h.maintenance_and_exit.is_some_and(|required| h.isolated_equity < required)
        {
            return Err(format!(
                "shared loss/margin budget exceeded: loss {loss}/{} free margin {} isolated equity {}/{:?}",
                mandate.maximum_loss_product_atoms,
                h.free_margin,
                h.isolated_equity,
                h.maintenance_and_exit,
            ));
        }
        Ok(())
    }
}
