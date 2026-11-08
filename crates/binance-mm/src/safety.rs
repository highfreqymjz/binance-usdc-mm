//! Strategy-independent execution interlocks. All times are local monotonic
//! milliseconds in one process epoch. Restart invalidates every health permit.
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub provenance: String,
    pub health_ttl_ms: u64,
    pub countdown_ms: u64,
    pub delivery_budget_ms: u64,
}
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
        Ok(())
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Safety {
    pub policy: Policy,
    pub clock_ms: u64,
    pub health: Option<Health>,
    pub renewal: Option<Renewal>,
    pub renewal_generation: u64,
    pub reservations: BTreeMap<String, Reservation>,
    /// Loss already consumed cannot be replenished by a health tick or profits.
    pub consumed_loss: i128,
    pub consumed_experiment: i128,
    pub experiment_charges: BTreeMap<String, i128>,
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
            renewal_generation: 0,
            reservations: BTreeMap::new(),
            consumed_loss: 0,
            consumed_experiment: 0,
            experiment_charges: BTreeMap::new(),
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
    }
    pub fn healthy(&self, rules: u64) -> bool {
        self.emergency_reason.is_none()
            && self
                .health
                .as_ref()
                .is_some_and(|h| h.valid(self.clock_ms, &self.policy, rules))
    }
    pub fn request_renewal(&mut self, rules: u64) -> Result<u64> {
        if !self.healthy(rules) {
            return Err("unhealthy process cannot renew deadman".into());
        }
        if self
            .renewal
            .as_ref()
            .is_some_and(|r| r.confirmed_at_ms.is_none())
        {
            return Err("unknown deadman renewal must be reconciled".into());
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
        Ok(())
    }
    pub fn armed(&self) -> bool {
        self.renewal.as_ref().is_some_and(|r| {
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
            return Err("shared loss/experiment/margin budget exceeded".into());
        }
        Ok(())
    }
    pub fn charge_experiment(&mut self, id: &str, loss: i128) -> Result<()> {
        if id.is_empty() || loss < 0 {
            return Err("invalid experiment charge".into());
        }
        if let Some(old) = self.experiment_charges.get(id) {
            return if *old == loss {
                Ok(())
            } else {
                Err("experiment charge conflict".into())
            };
        }
        self.consumed_experiment = self
            .consumed_experiment
            .checked_add(loss)
            .ok_or("experiment charge overflow")?;
        self.experiment_charges.insert(id.into(), loss);
        Ok(())
    }
}

/// No strategy or forecast enters this decision. Unknown exposure is never
/// inferred to be gone just because deadman's deadline elapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmergencyStep {
    Cancel { client_id: String },
    Reconcile { client_id: String },
    ReduceOnlyMarket { side: i64, quantity: i64 },
    VerifyFlat,
    Blocked(String),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitRules {
    pub version: u64,
    pub minimum: i64,
    pub maximum: i64,
    pub lot: i64,
    pub reduce_only_market_verified: bool,
}
pub fn emergency_step(state: &crate::runtime::State, rules: &ExitRules) -> Result<EmergencyStep> {
    use crate::orders::Pending;
    if rules.version != state.config.rule_version
        || rules.minimum <= 0
        || rules.maximum < rules.minimum
        || rules.lot <= 0
    {
        return Err("invalid emergency market rules".into());
    }
    for (id, order) in &state.orders {
        if !order.terminal {
            return Ok(if order.pending == Pending::None {
                EmergencyStep::Cancel {
                    client_id: id.clone(),
                }
            } else {
                EmergencyStep::Reconcile {
                    client_id: id.clone(),
                }
            });
        }
    }
    if !position_evidence_consistent(state) {
        return Ok(EmergencyStep::Blocked(
            "unresolved position or external-order evidence".into(),
        ));
    }
    if state.ledger.position == 0 {
        return Ok(EmergencyStep::VerifyFlat);
    }
    if !rules.reduce_only_market_verified {
        return Ok(EmergencyStep::Blocked(
            "reduceOnly MARKET capability not verified".into(),
        ));
    }
    let absolute = state
        .ledger
        .position
        .checked_abs()
        .ok_or("position magnitude overflow")?;
    let quantity = absolute.min(rules.maximum) / rules.lot * rules.lot;
    if quantity < rules.minimum {
        return Ok(EmergencyStep::Blocked(
            "residual inventory below legal market size".into(),
        ));
    }
    Ok(EmergencyStep::ReduceOnlyMarket {
        side: -state.ledger.position.signum(),
        quantity,
    })
}

pub fn position_evidence_consistent(state: &crate::runtime::State) -> bool {
    state
        .evidence
        .issues
        .iter()
        .all(|issue| issue == "recovery_required" || issue == "cash_reconciliation")
}
