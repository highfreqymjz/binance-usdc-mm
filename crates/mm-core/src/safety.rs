//! Strategy-independent execution interlocks. All times are local monotonic
//! milliseconds in one process epoch. Restart invalidates every health permit.
use crate::Result;
use imbl::OrdMap;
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
    pub strategy_valid_until_ms: u64,
    pub account_valid_until_ms: u64,
    pub transport_valid_until_ms: u64,
    pub book_epoch: u64,
    pub book_sequence: u64,
    pub mark: i64,
    pub rules_version: u64,
    /// Confirmed isolated resources in the ledger's money units; never future transfers.
    pub isolated_equity: i128,
    pub maintenance_and_exit: i128,
    pub free_margin: i128,
}
impl Health {
    fn valid(&self, now: u64, policy: &Policy, rules: u64) -> bool {
        now >= self.observed_at_ms
            && now - self.observed_at_ms < policy.health_ttl_ms
            && [
                self.public_valid_until_ms,
                self.private_valid_until_ms,
                self.strategy_valid_until_ms,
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
            && self.maintenance_and_exit >= 0
            && self.free_margin >= 0
            && self.isolated_equity >= self.maintenance_and_exit
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub loss: i128,
    pub experiment: i128,
    pub margin: i128,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Renewal {
    pub generation: u64,
    pub requested_at_ms: u64,
    pub confirmed_at_ms: Option<u64>,
}
/// Diagnostic comparison of one flat-to-flat interval. The existing risk
/// charges remain authoritative, including after a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentificationComparison {
    pub first_command: u64,
    pub reconciliation_ns: u64,
    pub opening_cash_18: i128,
    pub closing_cash_18: i128,
    pub charged_money_atoms: i128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub reservations: OrdMap<String, Reservation>,
    /// Loss already consumed cannot be replenished by a health tick or profits.
    pub consumed_loss: i128,
    pub consumed_experiment: i128,
    pub experiment_charges: OrdMap<String, i128>,
    #[serde(default, skip_serializing_if = "crate::ledger::cold::Index::is_empty")]
    pub(crate) archived_experiment_charges: crate::ledger::cold::Index<String, i128>,
    pub emergency_reason: Option<String>,
    /// Account-level cash cut for a group of outstanding identification commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identification_opening: Option<(u64, i128, i128)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_identification_comparison: Option<IdentificationComparison>,
    /// Open identification cycles (`RiskMandate::identification`), by their
    /// reservation id: the command that opened each and the trading wealth
    /// when it did. A cycle closes when its order is terminal and the
    /// position is flat; its realized loss is then charged to the
    /// experiment budget and its reservation released.
    pub identification_cycles: OrdMap<String, (u64, i128)>,
    /// Capital-neutral wealth at the start of the overlapping identification interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identification_start_wealth_18: Option<i128>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interval_accounting: bool,
    /// Rebuilt while replaying old decisions. The migration event carries the
    /// result so subsequent checkpoint and journal recovery agree.
    #[serde(skip)]
    pub(crate) historical_flat_opening_18: Option<i128>,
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
            reservations: OrdMap::new(),
            consumed_loss: 0,
            consumed_experiment: 0,
            experiment_charges: OrdMap::new(),
            archived_experiment_charges: Default::default(),
            emergency_reason: None,
            identification_opening: None,
            last_identification_comparison: None,
            identification_cycles: OrdMap::new(),
            identification_start_wealth_18: None,
            interval_accounting: false,
            historical_flat_opening_18: None,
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
        self.renewal.as_ref().is_some_and(|r| {
            r.confirmed_at_ms.is_none()
                && self.clock_ms.saturating_sub(r.requested_at_ms) < self.policy.delivery_budget_ms
        })
    }
    /// When the next renewal may be requested: right after an attempt in
    /// flight runs out of its delivery budget, else one interval after the
    /// latest attempt (confirmed or lost); now when there has been none.
    pub fn renewal_due_at_ms(&self) -> u64 {
        match &self.renewal {
            None => self.clock_ms,
            Some(r) if self.renewal_in_flight() => r
                .requested_at_ms
                .saturating_add(self.policy.delivery_budget_ms),
            Some(r) => r
                .requested_at_ms
                .saturating_add(self.policy.renewal_interval_ms()),
        }
    }
    pub fn renewal_due(&self) -> bool {
        !self.renewal_in_flight() && self.clock_ms >= self.renewal_due_at_ms()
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
        self.confirmed.as_ref().is_some_and(|r| {
            r.confirmed_at_ms.is_some()
                && self.clock_ms >= r.requested_at_ms
                && self.clock_ms - r.requested_at_ms
                    < self.policy.countdown_ms - self.policy.delivery_budget_ms
        })
    }
    pub fn reserve(&mut self, id: &str, reservation: Reservation) -> Result<()> {
        if id.is_empty()
            || reservation.loss < 0
            || reservation.experiment < 0
            || reservation.margin < 0
            || reservation.experiment > reservation.loss
        {
            return Err("invalid risk reservation".into());
        }
        if let Some(old) = self.reservations.get(id) {
            return if *old == reservation {
                Ok(())
            } else {
                Err("reservation identity conflict".into())
            };
        }
        self.reservations.insert(id.into(), reservation);
        Ok(())
    }
    pub fn check_budget(&self, mandate: &crate::risk::RiskMandate) -> Result<()> {
        let h = self
            .health
            .as_ref()
            .ok_or("missing account risk evidence")?;
        let (mut loss, mut experiment, mut margin) =
            (self.consumed_loss, self.consumed_experiment, 0_i128);
        for r in self.reservations.values() {
            loss = loss
                .checked_add(r.loss)
                .ok_or("loss reservation overflow")?;
            experiment = experiment
                .checked_add(r.experiment)
                .ok_or("experiment reservation overflow")?;
            margin = margin
                .checked_add(r.margin)
                .ok_or("margin reservation overflow")?;
        }
        if loss > mandate.maximum_loss_product_atoms
            || experiment > mandate.experiment_loss_product_atoms
            || margin > h.free_margin
            || h.isolated_equity < h.maintenance_and_exit
        {
            return Err(format!(
                "shared loss/experiment/margin budget exceeded: loss {loss}/{} experiment \
                 {experiment}/{} margin {margin}/{} isolated equity {}/{} over {} reservations",
                mandate.maximum_loss_product_atoms,
                mandate.experiment_loss_product_atoms,
                h.free_margin,
                h.isolated_equity,
                h.maintenance_and_exit,
                self.reservations.len(),
            ));
        }
        Ok(())
    }
    pub fn release(&mut self, id: &str) {
        self.reservations.remove(id);
    }
    pub(crate) fn archive_recovered_charges(&mut self) -> Result<()> {
        for (id, loss) in &self.experiment_charges {
            self.archived_experiment_charges.insert(id, loss)?;
        }
        self.experiment_charges.clear();
        Ok(())
    }

    pub fn charge_experiment(&mut self, id: &str, loss: i128) -> Result<()> {
        if id.is_empty() || loss < 0 {
            return Err("invalid experiment charge".into());
        }
        let key = id.to_owned();
        let previous = match self.experiment_charges.get(id) {
            Some(&old) => Some(old),
            None => self.archived_experiment_charges.get(&key)?,
        };
        if let Some(old) = previous {
            return if old == loss {
                Ok(())
            } else {
                Err("experiment charge conflict".into())
            };
        }
        self.consumed_experiment = self
            .consumed_experiment
            .checked_add(loss)
            .ok_or("experiment charge overflow")?;
        if self.interval_accounting {
            self.archived_experiment_charges.insert(&key, &loss)?;
        } else {
            self.experiment_charges.insert(key, loss);
        }
        Ok(())
    }
}
