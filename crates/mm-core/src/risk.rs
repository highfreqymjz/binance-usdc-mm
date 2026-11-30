use crate::Result;
use serde::{Deserialize, Serialize};



fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

/// Gross reach is derived from current account resources unless the mandate
/// supplies an additional explicit authorization cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GrossQuantityLimit {
    #[default]
    AccountResources,
    Unauthorized,
    Fixed(i64),
}

impl GrossQuantityLimit {
    fn from_account(&self) -> bool {
        matches!(self, Self::AccountResources)
    }

    /// Reserve both sides on account-funded mandates. An explicit gross
    /// authorization is enforced separately on the same exposure envelope.
    pub(crate) fn funding_quantity(self, position: i64, low: i64, high: i64) -> Result<i64> {
        let quantity = if self.from_account() {
            i128::from(high) - i128::from(low) + i128::from(position).abs()
        } else {
            i128::from(low).abs().max(i128::from(high).abs())
        };
        i64::try_from(quantity).map_err(|_| "funding quantity overflow".into())
    }

    pub(crate) fn fixed(self) -> Option<i64> {
        match self {
            Self::Fixed(limit) => Some(limit),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for GrossQuantityLimit {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(Option::<i64>::deserialize(deserializer)?.map_or(Self::Unauthorized, Self::Fixed))
    }
}

impl Serialize for GrossQuantityLimit {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.fixed().serialize(serializer)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskMandate {
    /// Authorization equity anchor for the persistent loss budget.
    pub loss_reference_equity_product_atoms: i128,
    /// Selects whether operating capital follows reconciled account equity or
    /// is capped by a separately authorized dedicated amount.
    pub capital_authorization: CapitalAuthorization,
    pub protected_product_atoms: i128,
    pub maximum_loss_product_atoms: i128,
    /// The operating authorization of the control path (final design §7.2,
    /// §8.3, §14.1): the profit-rate floor, the resource rates, the
    /// multiplier updates and the review horizon. Absent: no ordinary
    /// operating risk is eligible; identification orders stay possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating: Option<OperatingAuthorization>,
    /// Approves starting the operating period at the first complete flat
    /// reconciliation begun on or after this time and completed before T.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_start_not_before_ns: Option<u64>,
    /// Optional additional net exposure limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_absolute_quantity_atoms: Option<i64>,
    pub experiment_loss_product_atoms: i128,
    pub provenance: String,
    /// Final design §4.3: what the user must state explicitly before any
    /// new risk (explicit null: no new risk, protection stays available). The
    /// absolute authorization end T (ns).
    #[serde(deserialize_with = "required_nullable")]
    pub expires_ns: Option<u64>,
    /// Absolute terminal evaluation cut T_g. Protection has its own authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposal_cutoff_ns: Option<u64>,
    /// Which sides may be quoted (one-sided, two-sided, or neither).
    #[serde(deserialize_with = "required_nullable")]
    pub quote_sides: Option<QuoteSides>,
    /// Gross reachable quantity: |position| plus every remaining live,
    /// pending or unknown order on both sides (`max_absolute_quantity_atoms`
    /// bounds the net reachable position).
    #[serde(default, skip_serializing_if = "GrossQuantityLimit::from_account")]
    pub max_gross_quantity_atoms: GrossQuantityLimit,
    /// Identity of the approved terminal/exit policy g (what happens at T).
    #[serde(deserialize_with = "required_nullable")]
    pub exit_policy: Option<String>,
    /// The explicit authorization to obtain own-order execution evidence
    /// (final production contract §10): until `expires_ns` (at most the
    /// mandate's T), passive post-only Maker orders of the venue's smallest
    /// legal size may be sent while the release's own-execution laws are
    /// still NotIdentified, each funded by the experiment budget
    /// (`experiment_loss_product_atoms`) at its worst-case exit cost, and
    /// only where observation, belief, full-horizon path risk and every
    /// hard authorization check are ready. These are identification orders,
    /// never economically qualified market making. Absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identification: Option<IdentificationScope>,
}

/// The operating authorization the Learner evaluates and updates the
/// constraints under. Every rate is per second of real elapsed time in the
/// settlement currency (money units, not atoms).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingAuthorization {
    /// g_{Π,min}: the net profit rate floor (money/s).
    pub minimum_profit_rate: f64,
    /// Upper bound of the running-risk rate g_R (money²/s).
    pub running_risk_rate_limit: f64,
    /// Upper bound of venue requests spent on economic commands (1/s).
    pub request_rate_limit: f64,
    /// Upper bound of capital occupancy (money, as margin held).
    pub capital_limit: f64,
    /// ρ_max: the finite-horizon loss-touch probability bound (final design
    /// §7.2, §9), reported only against a valid statistical/tail bound.
    pub maximum_loss_touch_probability: f64,
    /// Explicit permission to qualify on deterministic price stress instead
    /// of a statistical loss-touch certificate. Absent requires a certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_stress: Option<OperatingStress>,
    /// η of each multiplier update (final design §9): the scale-normalised
    /// feedback λ ← Proj_D(λ + η e / √(v + ε)) on the constraint's violation
    /// e, with v its running signal variance over completed windows.
    pub risk_multiplier_step: f64,
    pub request_multiplier_step: f64,
    pub capital_multiplier_step: f64,
    /// The projection domain D = [0, cap] of each multiplier.
    pub risk_multiplier_cap: f64,
    pub request_multiplier_cap: f64,
    pub capital_multiplier_cap: f64,
    /// Largest change of any multiplier in one window.
    pub maximum_multiplier_step: f64,
    /// ε: the noise floor of the normalising signal scale.
    pub signal_noise_floor: f64,
    /// Initial constraints before any completed evidence window.
    pub initial_risk_multiplier: f64,
    /// The frozen evidence window the realized rates are measured on (s),
    /// and the smallest number of booked Maker fills a window needs before
    /// it may move a multiplier.
    pub evidence_window_seconds: f64,
    pub minimum_window_fills: u64,
    /// Review horizon of one decision step (s).
    pub review_seconds: f64,
    /// How many completed windows in a row may miss the profit floor before
    /// the operating eligibility is withdrawn.
    pub maximum_missed_windows: u32,
}
impl OperatingAuthorization {
    pub fn validate(&self) -> Result<()> {
        let finite = |x: f64| x.is_finite();
        if !finite(self.minimum_profit_rate)
            || !(finite(self.running_risk_rate_limit) && self.running_risk_rate_limit > 0.0)
            || !(finite(self.request_rate_limit) && self.request_rate_limit > 0.0)
            || !(finite(self.capital_limit) && self.capital_limit > 0.0)
            || !(0.0..=1.0).contains(&self.maximum_loss_touch_probability)
            || self.operating_stress.is_some_and(|stress| {
                !(1..10_000).contains(&stress.price_move_bps)
                    || stress.maximum_incremental_loss_product_atoms <= 0
            })
            || [
                self.risk_multiplier_step,
                self.request_multiplier_step,
                self.capital_multiplier_step,
                self.initial_risk_multiplier,
            ]
            .iter()
            .any(|x| !finite(*x) || *x < 0.0)
            || [
                self.risk_multiplier_cap,
                self.request_multiplier_cap,
                self.capital_multiplier_cap,
                self.maximum_multiplier_step,
                self.signal_noise_floor,
            ]
            .iter()
            .any(|x| !finite(*x) || *x <= 0.0)
            || self.initial_risk_multiplier > self.risk_multiplier_cap
            || !(finite(self.evidence_window_seconds) && self.evidence_window_seconds > 0.0)
            || self.minimum_window_fills == 0
            || !(finite(self.review_seconds) && self.review_seconds > 0.0)
            || self.maximum_missed_windows == 0
        {
            return Err("invalid operating authorization".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingStress {
    pub price_move_bps: u32,
    pub maximum_incremental_loss_product_atoms: i128,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatingRiskStatus {
    #[default]
    Unqualified,
    StressPassed,
    StressLimitExceeded,
}

impl OperatingRiskStatus {
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            Self::Unqualified => Some("operating risk evidence is unqualified"),
            Self::StressLimitExceeded => Some("authorized operating stress limit exceeded"),
            Self::StressPassed => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "basis",
    content = "limit_product_atoms",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CapitalAuthorization {
    AccountEquity,
    DedicatedAmount(i128),
}

impl CapitalAuthorization {
    pub fn eligible_equity(self, account_equity: i128) -> i128 {
        match self {
            Self::AccountEquity => account_equity,
            Self::DedicatedAmount(limit) => account_equity.min(limit),
        }
    }

    fn dedicated_limit(self) -> Option<i128> {
        match self {
            Self::AccountEquity => None,
            Self::DedicatedAmount(limit) => Some(limit),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentificationScope {
    pub expires_ns: u64,
    /// Maximum elapsed nanoseconds between reviews of an identification order.
    pub review_ns: u64,
    /// Maximum wall-clock time spent evaluating one identification decision.
    pub maximum_solver_time_ns: u64,
    /// Maximum counted operations spent evaluating one identification decision.
    pub maximum_solver_work: usize,
    /// Real own-order fills required for service qualification.
    pub minimum_fills: u64,
    /// Maximum age of observations in the current execution regime.
    pub evidence_window_ns: u64,
    /// Minimum physically timed outcomes required per command operation.
    pub minimum_effect_samples: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSides {
    pub bid: bool,
    pub ask: bool,
}
impl RiskMandate {
    pub fn validate(&self) -> Result<()> {
        if let Some(operating) = &self.operating {
            operating.validate()?;
        }
        if self.provenance.is_empty()
            || self
                .capital_authorization
                .dedicated_limit()
                .is_some_and(|limit| limit <= 0)
            || self.loss_reference_equity_product_atoms <= 0
            || self.protected_product_atoms < 0
            || self.maximum_loss_product_atoms <= 0
            || self.operating_start_not_before_ns.is_some_and(|start| {
                self.operating.is_none() || self.expires_ns.is_none_or(|end| start >= end)
            })
            || self.loss_reference_equity_product_atoms
                .checked_sub(self.protected_product_atoms)
                .is_none_or(|available| available < self.maximum_loss_product_atoms)
            || self.max_absolute_quantity_atoms.is_some_and(|net| net <= 0)
            || self.experiment_loss_product_atoms < 0
            || self
                .capital_authorization
                .dedicated_limit()
                .is_some_and(|limit| {
                    self.protected_product_atoms > limit
                        || self.maximum_loss_product_atoms > limit - self.protected_product_atoms
                })
            || self.experiment_loss_product_atoms > self.maximum_loss_product_atoms
            || self.expires_ns == Some(0)
            || self.disposal_cutoff_ns.is_some_and(|cutoff| {
                self.expires_ns.is_none_or(|end| cutoff < end) || self.exit_policy.is_none()
            })
            || self.max_gross_quantity_atoms.fixed().is_some_and(|g| {
                g <= 0 || self.max_absolute_quantity_atoms.is_some_and(|net| g < net)
            })
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        if let Some(scope) = &self.identification
            && (self.experiment_loss_product_atoms <= 0
                || scope.expires_ns == 0
                || scope.review_ns == 0
                || scope.maximum_solver_time_ns == 0
                || scope.maximum_solver_time_ns > scope.review_ns
                || scope.maximum_solver_work == 0
                || scope.evidence_window_ns < scope.review_ns
                || scope.minimum_fills == 0
                || scope.minimum_effect_samples == 0
                || self.expires_ns.is_none_or(|t| scope.expires_ns > t))
        {
            return Err(
                "identification needs an experiment budget and an end within the mandate's T"
                    .into(),
            );
        }
        Ok(())
    }
    /// The mandate states everything new risk needs (§4.3): T, T_g, quoted
    /// sides, gross and holding limits and the exit policy g.
    pub fn complete(&self) -> Result<()> {
        self.validate()?;
        if self.expires_ns.is_none()
            || self.disposal_cutoff_ns.is_none()
            || self.quote_sides.is_none_or(|s| !s.bid && !s.ask)
            || self.max_gross_quantity_atoms == GrossQuantityLimit::Unauthorized
            || self.exit_policy.is_none()
        {
            return Err(
                "risk mandate incomplete (T, T_g, quoted sides, gross authorization, exit policy g): no new risk"
                    .into(),
            );
        }
        Ok(())
    }
    /// Whether the mandate lets `side` (positive: bids) be quoted.
    pub fn allows_side(&self, side: i64) -> bool {
        self.quote_sides
            .is_some_and(|s| if side > 0 { s.bid } else { s.ask })
    }
    fn exceeds_net_limit(&self, magnitude: i128) -> bool {
        self.max_absolute_quantity_atoms
            .is_some_and(|cap| magnitude > i128::from(cap))
    }

    pub fn exposure(&self, lo: i64, hi: i64) -> Result<()> {
        self.validate()?;
        if lo > hi
            || self.exceeds_net_limit(i128::from(lo).abs())
            || self.exceeds_net_limit(i128::from(hi).abs())
        {
            return Err("reachable exposure exceeds mandate".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bracket {
    pub floor: i128,
    pub cap: i128,
    pub rate_numerator: i128,
    pub rate_denominator: i128,
    pub cumulative: i128,
}
/// Inputs already include account-specific notional scaling. Round required margin upward.
pub fn maintenance(notional: i128, brackets: &[Bracket]) -> Result<i128> {
    if notional < 0 || brackets.is_empty() {
        return Err("invalid margin inputs".into());
    }
    let mut last = 0;
    for b in brackets {
        if b.floor != last
            || b.cap <= b.floor
            || b.rate_numerator < 0
            || b.rate_denominator <= 0
            || b.cumulative < 0
        {
            return Err("invalid margin schedule".into());
        }
        last = b.cap;
    }
    if notional == 0 {
        return Ok(0);
    }
    let b = brackets
        .iter()
        .find(|b| notional >= b.floor && notional < b.cap)
        .ok_or("unsupported margin bracket")?;
    let product = notional
        .checked_mul(b.rate_numerator)
        .ok_or("margin overflow")?;
    let raw = product / b.rate_denominator + i128::from(product % b.rate_denominator != 0);
    raw.checked_sub(b.cumulative)
        .filter(|x| *x >= 0)
        .ok_or("invalid maintenance amount".into())
}

