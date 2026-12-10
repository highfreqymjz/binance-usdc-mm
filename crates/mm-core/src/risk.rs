use crate::{
    Result,
    control::reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_COUNT},
};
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

    /// Gross funding includes each outstanding side and the held inventory.
    pub(crate) fn funding_quantity(position: i64, low: i64, high: i64) -> Result<i64> {
        let quantity = i128::from(high) - i128::from(low) + i128::from(position).abs();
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
    /// The approved weights of the net reward (`OperatingAuthorization`).
    /// Absent: no ordinary operating risk is eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating: Option<OperatingAuthorization>,
    /// Approves starting the operating period at the first complete flat
    /// reconciliation begun on or after this time and completed before T.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_start_not_before_ns: Option<u64>,
    /// Optional additional net exposure limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_absolute_quantity_atoms: Option<i64>,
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
}

/// The owner's approved weights of the one net reward (final design §2):
///
///   r = D_X − μ R_X − ν_req c_req − ν_cap c_cap,
///
/// D_X the self-financing X wealth change, R_X = Σ (u q_−)² (ΔX)² the
/// approved BBO exposure proxy (USDC²), c_req the priced venue requests and
/// c_cap the capital money·seconds (USDC·s). Every weight is an owner
/// authorization: none is learned, stepped or capped by the system, and no
/// profit floor or rate limit is part of the objective.
/// Hard limits (margin, request windows, loss budget, the stress loss
/// limit below, protection) bound the legal domain separately and are
/// never priced a second time here.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingAuthorization {
    pub risk_preference: RiskPreference,
    /// ν_req: settlement currency per priced venue request (Post, Amend,
    /// Cancel). Protective reductions use the separate safety budget.
    pub request_price: f64,
    /// ν_cap: settlement currency per settlement-currency second of capital
    /// occupied (s⁻¹).
    pub capital_seconds_price: f64,
    /// Optional authorized deterministic price scenario and the incremental
    /// loss limit Core enforces on it before admitting new exposure. A hard
    /// limit, not an objective weight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_stress: Option<OperatingStress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingStress {
    pub price_move_bps: u32,
    pub maximum_incremental_loss_product_atoms: i128,
}

/// How μ is approved. A relative γ is converted once per compatible
/// release against the reconciled authorized operating equity W* frozen
/// with it; an absolute μ is used as approved.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "basis", rename_all = "snake_case", deny_unknown_fields)]
pub enum RiskPreference {
    /// μ in inverse settlement currency (USDC⁻¹).
    Absolute { mu: f64 },
    /// Dimensionless γ ≥ 0; μ = γ / W* (USDC⁻¹).
    Relative { gamma: f64 },
}

impl OperatingAuthorization {
    pub fn validate(&self) -> Result<()> {
        let weight = match self.risk_preference {
            RiskPreference::Absolute { mu } => mu,
            RiskPreference::Relative { gamma } => gamma,
        };
        if [weight, self.request_price, self.capital_seconds_price]
            .iter()
            .any(|x| !x.is_finite() || *x < 0.0)
            || self.operating_stress.is_some_and(|stress| {
                !(1..10_000).contains(&stress.price_move_bps)
                    || stress.maximum_incremental_loss_product_atoms <= 0
            })
        {
            return Err("invalid operating authorization".into());
        }
        Ok(())
    }

    /// The weights of one compatible release. `operating_equity` is W* in
    /// settlement currency (`RiskMandate::operating_equity`), frozen with
    /// the release; only a relative preference reads it. A relative
    /// preference without a positive W* has no approved μ: Unknown, never a
    /// default.
    pub fn constraints(&self, operating_equity: Option<f64>) -> Result<OperatingConstraints> {
        self.validate()?;
        let running_risk = match self.risk_preference {
            RiskPreference::Absolute { mu } => mu,
            RiskPreference::Relative { gamma } => {
                let equity = operating_equity.filter(|w| w.is_finite() && *w > 0.0).ok_or(
                    "Unknown: a relative risk preference needs a positive reconciled operating equity W*",
                )?;
                gamma / equity
            }
        };
        let mut resources = vec![0.0; RESOURCE_COUNT];
        resources[REQUESTS] = self.request_price;
        resources[CAPITAL_SECONDS] = self.capital_seconds_price;
        let constraints = OperatingConstraints { running_risk, resources };
        constraints.validate()?;
        Ok(constraints)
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
            || self
                .capital_authorization
                .dedicated_limit()
                .is_some_and(|limit| {
                    self.protected_product_atoms > limit
                        || self.maximum_loss_product_atoms > limit - self.protected_product_atoms
                })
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
    /// W*: the reconciled account equity this authorization lets operate,
    /// net of the protected equity, in settlement currency. The capital
    /// basis caps it (`CapitalAuthorization`); a non-positive value leaves
    /// nothing to operate.
    pub fn operating_equity(&self, account_equity_atoms: i128, money_decimals: u8) -> Result<f64> {
        self.validate()?;
        let atoms = self
            .capital_authorization
            .eligible_equity(account_equity_atoms)
            .checked_sub(self.protected_product_atoms)
            .ok_or("operating equity overflow")?;
        let scale = 10_f64.powi(i32::from(money_decimals));
        Ok(atoms as f64 / scale)
    }

    /// Whether the mandate lets `side` (positive: bids) be quoted.
    pub fn allows_side(&self, side: i64) -> bool {
        self.quote_sides
            .is_some_and(|s| if side > 0 { s.bid } else { s.ask })
    }

    /// Additional ordinary quote lots inside the currently reachable hard
    /// exposure domain. Model support, the signed net cap and a fixed gross
    /// authorization all constrain this result. Account margin and
    /// price-specific venue filters are applied by the caller at the actual
    /// candidate price. Economic capital-time remains a scored path resource.
    pub(crate) fn quote_capacity_lots(
        &self,
        side: i8,
        reachable_atoms: (i64, i64),
        current_gross_atoms: i64,
        lot_atoms: i64,
        supported_inventory_lots: i64,
    ) -> Result<Option<i64>> {
        if !matches!(side, -1 | 1)
            || reachable_atoms.0 > reachable_atoms.1
            || current_gross_atoms < 0
            || lot_atoms <= 0
            || supported_inventory_lots < 0
            || reachable_atoms.0 % lot_atoms != 0
            || reachable_atoms.1 % lot_atoms != 0
            || current_gross_atoms % lot_atoms != 0
        {
            return Err("invalid authorized quote-domain inputs".into());
        }
        self.validate()?;
        if !self.allows_side(i64::from(side)) {
            return Ok(None);
        }

        let lot = i128::from(lot_atoms);
        let support_atoms = i128::from(supported_inventory_lots) * lot;
        let (low, high) = (i128::from(reachable_atoms.0), i128::from(reachable_atoms.1));
        let support_room = if side > 0 {
            support_atoms - high
        } else {
            support_atoms + low
        };
        let net_room = self.max_absolute_quantity_atoms.map_or(i128::MAX, |limit| {
            if side > 0 {
                i128::from(limit) - high
            } else {
                i128::from(limit) + low
            }
        });
        let gross_room = match self.max_gross_quantity_atoms {
            GrossQuantityLimit::AccountResources => i128::MAX,
            GrossQuantityLimit::Unauthorized => 0,
            GrossQuantityLimit::Fixed(limit) => {
                i128::from(limit) - i128::from(current_gross_atoms)
            }
        };
        let capacity = (support_room.min(net_room).min(gross_room).max(0) / lot)
            .min(i128::from(i64::MAX));
        let capacity = i64::try_from(capacity).map_err(|_| "authorized quote capacity overflow")?;
        Ok(Some(capacity))
    }

    fn exceeds_net_limit(&self, magnitude: i128) -> bool {
        self.max_absolute_quantity_atoms
            .is_some_and(|cap| magnitude > i128::from(cap))
    }

    pub fn exposure(&self, lo: i64, hi: i64) -> Result<()> {
        self.validate()?;
        self.exposure_with_validated_mandate(lo, hi)
    }

    /// Check an exposure interval after the caller has validated this
    /// immutable mandate at the enclosing operation boundary.
    pub(crate) fn exposure_with_validated_mandate(&self, lo: i64, hi: i64) -> Result<()> {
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


#[cfg(test)]
mod tests {
    use super::*;

    fn authorization(risk_preference: RiskPreference) -> OperatingAuthorization {
        OperatingAuthorization {
            risk_preference, request_price: 0.0001, capital_seconds_price: 2e-9,
            operating_stress: Some(OperatingStress {
                price_move_bps: 500, maximum_incremental_loss_product_atoms: 5_000_000,
            }),
        }
    }

    /// An absolute μ is used as approved; W* is not read.
    #[test]
    fn absolute_mu_is_the_approved_weight_whatever_the_equity() {
        let approved = authorization(RiskPreference::Absolute { mu: 0.25 });
        for equity in [None, Some(10.0), Some(1e6)] {
            let constraints = approved.constraints(equity).unwrap();
            assert_eq!(constraints.running_risk, 0.25);
            assert_eq!(constraints.resources[REQUESTS], 0.0001);
            assert_eq!(constraints.resources[CAPITAL_SECONDS], 2e-9);
        }
    }

    /// μ = γ / W* with W* frozen per release; without a positive W* there
    /// is no approved μ (Unknown), never a default.
    #[test]
    fn relative_gamma_freezes_mu_against_the_operating_equity() {
        let approved = authorization(RiskPreference::Relative { gamma: 2.0 });
        assert_eq!(approved.constraints(Some(50.0)).unwrap().running_risk, 0.04);
        assert_eq!(approved.constraints(Some(200.0)).unwrap().running_risk, 0.01);
        for equity in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
            assert!(approved.constraints(equity).unwrap_err().to_string().starts_with("Unknown"));
        }
    }

    #[test]
    fn negative_or_non_finite_weights_are_not_authorizations() {
        for bad in [
            authorization(RiskPreference::Absolute { mu: -1e-9 }),
            authorization(RiskPreference::Relative { gamma: f64::INFINITY }),
            OperatingAuthorization { request_price: -1.0, ..authorization(RiskPreference::Absolute { mu: 0.0 }) },
            OperatingAuthorization { capital_seconds_price: f64::NAN, ..authorization(RiskPreference::Absolute { mu: 0.0 }) },
            OperatingAuthorization {
                operating_stress: Some(OperatingStress { price_move_bps: 0, maximum_incremental_loss_product_atoms: 1 }),
                ..authorization(RiskPreference::Absolute { mu: 0.0 })
            },
        ] {
            assert!(bad.validate().is_err());
            assert!(bad.constraints(Some(50.0)).is_err());
        }
    }

    /// The retired dual controller (multiplier steps, caps, profit floor,
    /// rate limits, evidence window) is not an accepted encoding: each
    /// retired field added to an otherwise valid authorization is refused.
    #[test]
    fn the_retired_multiplier_controller_is_rejected() {
        let current = r#""risk_preference":{"basis":"absolute","mu":0.5},"request_price":0.0,"capital_seconds_price":0.0"#;
        let parse = |extra: &str| serde_json::from_str::<OperatingAuthorization>(&format!("{{{current}{extra}}}"));
        assert_eq!(parse("").unwrap().risk_preference, RiskPreference::Absolute { mu: 0.5 });
        // The Core stress loss limit stays an accepted hard limit.
        let stressed = parse(r#","operating_stress":{"price_move_bps":500,"maximum_incremental_loss_product_atoms":5000000}"#).unwrap();
        assert!(stressed.operating_stress.is_some());
        for retired in [
            r#","minimum_profit_rate":0.0"#, r#","running_risk_rate_limit":1.0"#, r#","request_rate_limit":1.0"#,
            r#","capital_limit":50.0"#, r#","risk_multiplier_step":0.1"#, r#","request_multiplier_step":0.1"#,
            r#","capital_multiplier_step":0.1"#, r#","risk_multiplier_cap":1.0"#, r#","request_multiplier_cap":1.0"#,
            r#","capital_multiplier_cap":1.0"#, r#","maximum_multiplier_step":0.1"#, r#","signal_noise_floor":0.1"#,
            r#","initial_risk_multiplier":0.5"#, r#","evidence_window_seconds":60.0"#,
        ] {
            let refused = parse(retired).unwrap_err().to_string();
            assert!(refused.contains("unknown field"), "{retired}: {refused}");
        }
    }

    fn mandate(capital_authorization: CapitalAuthorization) -> RiskMandate {
        RiskMandate {
            loss_reference_equity_product_atoms: 100_000_000,
            capital_authorization,
            protected_product_atoms: 20_000_000,
            maximum_loss_product_atoms: 10_000_000,
            operating: Some(authorization(RiskPreference::Relative { gamma: 1.0 })),
            operating_start_not_before_ns: None,
            max_absolute_quantity_atoms: None,
            provenance: "test".into(),
            expires_ns: Some(10),
            disposal_cutoff_ns: Some(20),
            quote_sides: Some(QuoteSides { bid: true, ask: true }),
            max_gross_quantity_atoms: GrossQuantityLimit::AccountResources,
            exit_policy: Some("reduce".into()),
        }
    }

    /// W* is the reconciled equity the capital basis admits, net of the
    /// protected equity: a dedicated amount caps it, account growth does
    /// not widen it, a loss below protection leaves nothing to operate.
    #[test]
    fn operating_equity_follows_the_capital_basis_net_of_protection() {
        let account = mandate(CapitalAuthorization::AccountEquity);
        assert_eq!(account.operating_equity(90_000_000, 6).unwrap(), 70.0);
        let dedicated = mandate(CapitalAuthorization::DedicatedAmount(70_000_000));
        assert_eq!(dedicated.operating_equity(90_000_000, 6).unwrap(), 50.0);
        assert_eq!(dedicated.operating_equity(60_000_000, 6).unwrap(), 40.0);
        assert!(account.operating_equity(15_000_000, 6).unwrap() < 0.0);
        let relative = account.operating.unwrap();
        let equity = account.operating_equity(15_000_000, 6).unwrap();
        assert!(relative.constraints(Some(equity)).is_err());
        assert_eq!(relative.constraints(Some(account.operating_equity(70_000_000, 6).unwrap())).unwrap().running_risk, 0.02);
    }

    /// The quote domain is sized on every reachable obligation: with a net
    /// cap of 5 lots, a buy of 3 whose Amend to a new buy of 3 is in flight
    /// reaches +6 (both generations can fill), so no further buy is
    /// authorized; once the old generation is gone it reaches +3 and 2 lots
    /// remain. A fixed gross cap of 8 counts both generations and the held
    /// position too.
    #[test]
    fn the_quote_domain_counts_every_reachable_generation() {
        let net = RiskMandate { max_absolute_quantity_atoms: Some(5), ..mandate(CapitalAuthorization::AccountEquity) };
        assert_eq!(net.quote_capacity_lots(1, (0, 6), 6, 1, 100).unwrap(), Some(0));
        assert_eq!(net.quote_capacity_lots(1, (0, 3), 3, 1, 100).unwrap(), Some(2));
        // The sell side still has the net room down to −5.
        assert_eq!(net.quote_capacity_lots(-1, (0, 6), 6, 1, 100).unwrap(), Some(5));
        let gross = RiskMandate {
            max_gross_quantity_atoms: GrossQuantityLimit::Fixed(8), ..mandate(CapitalAuthorization::AccountEquity)
        };
        // Held 1 plus both generations (6): gross 7, one lot left on either side.
        assert_eq!(gross.quote_capacity_lots(-1, (1, 7), 7, 1, 100).unwrap(), Some(1));
        assert_eq!(gross.quote_capacity_lots(1, (1, 7), 7, 1, 100).unwrap(), Some(1));
    }
}
