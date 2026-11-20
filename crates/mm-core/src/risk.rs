use crate::Result;
use serde::{Deserialize, Serialize};

pub use crate::joint::qvi::cell_enclosure::Interval as PathInterval;

fn default_unknown_wealth() -> bool {
    true
}

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskMandate {
    pub capital_product_atoms: i128,
    pub protected_product_atoms: i128,
    pub maximum_loss_product_atoms: i128,
    pub max_absolute_quantity_atoms: i64,
    pub experiment_loss_product_atoms: i128,
    pub provenance: String,
    /// Final design §4.3: what the user must state explicitly before any
    /// new risk (explicit null: no new risk, protection stays available). The
    /// absolute authorization end T (ns).
    #[serde(deserialize_with = "required_nullable")]
    pub expires_ns: Option<u64>,
    /// Which sides may be quoted (one-sided, two-sided, or neither).
    #[serde(deserialize_with = "required_nullable")]
    pub quote_sides: Option<QuoteSides>,
    /// Gross reachable quantity: |position| plus every remaining live,
    /// pending or unknown order on both sides (`max_absolute_quantity_atoms`
    /// bounds the net reachable position).
    #[serde(deserialize_with = "required_nullable")]
    pub max_gross_quantity_atoms: Option<i64>,
    /// Longest a nonzero position may be held before new risk stops (only
    /// protective cancels/reduces then).
    #[serde(deserialize_with = "required_nullable")]
    pub max_holding_ns: Option<u64>,
    /// Directional exposure-time budget: Σ |position| (quantity atoms) × ns
    /// over the authorization; used up, no new risk (§3.1 r, §4.3).
    #[serde(deserialize_with = "required_nullable")]
    pub max_exposure_atom_ns: Option<u128>,
    /// Identity of the approved terminal/exit policy g (what happens at T).
    #[serde(deserialize_with = "required_nullable")]
    pub exit_policy: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteSides {
    pub bid: bool,
    pub ask: bool,
}
impl RiskMandate {
    pub fn validate(&self) -> Result<()> {
        if self.provenance.is_empty()
            || self.capital_product_atoms <= 0
            || self.protected_product_atoms < 0
            || self.maximum_loss_product_atoms <= 0
            || self.max_absolute_quantity_atoms <= 0
            || self.experiment_loss_product_atoms < 0
            || self.protected_product_atoms > self.capital_product_atoms
            || self.maximum_loss_product_atoms
                > self.capital_product_atoms - self.protected_product_atoms
            || self.experiment_loss_product_atoms > self.maximum_loss_product_atoms
            || self.expires_ns == Some(0)
            || self
                .max_gross_quantity_atoms
                .is_some_and(|g| g < self.max_absolute_quantity_atoms)
            || self.max_holding_ns == Some(0)
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
        {
            return Err("invalid externally supplied risk mandate".into());
        }
        Ok(())
    }
    /// The mandate states everything new risk needs (§4.3): T, quoted
    /// sides, gross and holding limits and the exit policy g.
    pub fn complete(&self) -> Result<()> {
        self.validate()?;
        if self.expires_ns.is_none()
            || self.quote_sides.is_none_or(|s| !s.bid && !s.ask)
            || self.max_gross_quantity_atoms.is_none()
            || self.max_holding_ns.is_none()
            || self.max_exposure_atom_ns.is_none()
            || self.exit_policy.is_none()
        {
            return Err(
                "risk mandate incomplete (T, quoted sides, gross and holding limits, exit policy g): no new risk"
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
    pub fn exposure(&self, lo: i64, hi: i64) -> Result<()> {
        self.validate()?;
        if lo > hi
            || i128::from(lo).abs() > i128::from(self.max_absolute_quantity_atoms)
            || i128::from(hi).abs() > i128::from(self.max_absolute_quantity_atoms)
        {
            return Err("reachable exposure exceeds mandate".into());
        }
        Ok(())
    }
}
#[cfg(test)]
mod mandate_schema_tests {
    use super::RiskMandate;

    fn explicit_unapproved() -> serde_json::Value {
        let config: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        config["core"]["mandate"].clone()
    }

    #[test]
    fn every_mandate_field_is_required_even_when_its_value_is_nullable() {
        let original = explicit_unapproved();
        for key in original.as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<RiskMandate>(missing).is_err(),
                "accepted missing {key}"
            );
        }
        let mut unknown = original;
        unknown["implicit_approval"] = true.into();
        assert!(serde_json::from_value::<RiskMandate>(unknown).is_err());
    }

    #[test]
    fn explicit_null_round_trip_cannot_authorize_risk() {
        let original = explicit_unapproved();
        let mandate: RiskMandate = serde_json::from_value(original.clone()).unwrap();
        mandate.validate().unwrap();
        assert!(mandate.complete().is_err());
        assert!(!mandate.allows_side(1) && !mandate.allows_side(-1));
        assert_eq!(serde_json::to_value(&mandate).unwrap(), original);
        for key in [
            "capital_product_atoms",
            "protected_product_atoms",
            "maximum_loss_product_atoms",
            "max_absolute_quantity_atoms",
            "experiment_loss_product_atoms",
            "provenance",
        ] {
            let mut invalid = original.clone();
            invalid[key] = serde_json::Value::Null;
            assert!(
                serde_json::from_value::<RiskMandate>(invalid).is_err(),
                "accepted null {key}"
            );
        }
    }
}

/// Weighted empirical ES; alpha is a risk preference, not a learned threshold.
pub fn expected_shortfall(losses: &[(f64, f64)], alpha: f64) -> Result<f64> {
    if losses.is_empty()
        || !alpha.is_finite()
        || !(0.0..1.0).contains(&alpha)
        || losses
            .iter()
            .any(|(l, w)| !l.is_finite() || !w.is_finite() || *w < 0.)
    {
        return Err("invalid tail distribution".into());
    }
    let sum: f64 = losses.iter().map(|x| x.1).sum();
    if !sum.is_finite() || sum <= 0. {
        return Err("zero/invalid mass".into());
    }
    let mut xs = losses.to_vec();
    xs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut left = 1. - alpha;
    let mut tail = 0.;
    for (l, w) in xs {
        let take = (w / sum).min(left);
        tail += take * l;
        left -= take;
        if left <= 0. {
            break;
        }
    }
    let es = tail / (1. - alpha);
    if !es.is_finite() {
        return Err("tail overflow".into());
    }
    Ok(es)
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

/// The authoritative mandate and units for physical path resources (§4.3/6.5).
/// Money is in whole settlement currency units, quantity in exchange quantity
/// atoms, and time in seconds relative to `time_origin_ns`. Capital transfers
/// are excluded from the wealth supplied to this contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRiskContract {
    pub mandate: RiskMandate,
    pub time_origin_ns: u64,
    pub initial_cash_product_atoms: i128,
    pub money_decimals: u8,
    /// Exchange margin law of a Binance ISOLATED position (final design
    /// §4.4, §6.5). None: the margin path is unknown after every positive
    /// duration and every jump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated_margin: Option<IsolatedMarginLaw>,
}

/// Binance ISOLATED margin with automatic margin addition off (verified by
/// `binance_mode`): on a segment with no fill, fee, funding or transfer the
/// isolated wallet is constant, so the position's margin buffer
///
///   B(M) = isolatedWallet + q·(M − entry)·multiplier − MM(|q|·M·multiplier)
///
/// changes from an observed B(M0) by exactly the unrealized-PnL change minus
/// the maintenance change, with MM the venue's bracket schedule. Every
/// quantity here comes from the exchange (leverageBracket, contract units).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedMarginLaw {
    pub brackets: Vec<Bracket>,
    /// Price atoms of one model tick (the mark coordinate's unit).
    pub price_atoms_per_tick: i64,
    /// Money atoms per (price atom × quantity atom), as an exact ratio.
    pub notional_multiplier: i128,
}
impl IsolatedMarginLaw {
    pub fn validate(&self) -> Result<()> {
        maintenance(0, &self.brackets)?;
        if self.price_atoms_per_tick <= 0 || self.notional_multiplier <= 0 {
            return Err("invalid isolated margin law".into());
        }
        Ok(())
    }
    /// Exact range of the maintenance margin (money atoms) of |q| over every
    /// mark in `mark` (ticks). The schedule is nondecreasing on each bracket,
    /// so its extremes on the interval are at the interval and bracket ends.
    fn maintenance_range(&self, quantity_atoms: i64, mark: PathInterval) -> Result<(i128, i128)> {
        mark.validate()?;
        if !(mark.lower > 0.0) {
            return Err("isolated margin mark outside positive prices".into());
        }
        let quantity = i128::from(quantity_atoms).abs();
        // Enclose the integer scale itself before multiplication. One ULP
        // around a product with a rounded scale need not cover both errors.
        let price = mul_interval(
            mark,
            integer_interval(i128::from(self.price_atoms_per_tick)),
        )?;
        let low_atoms = price.lower.floor().max(0.0);
        let high_atoms = price.upper.ceil();
        // i64::MAX rounds up to 2^63 in binary64; that endpoint is out of range.
        if high_atoms >= i64::MAX as f64 {
            return Err("isolated margin price outside exact range".into());
        }
        let notional = |price: i128| -> Result<i128> {
            price
                .checked_mul(quantity)
                .and_then(|n| n.checked_mul(self.notional_multiplier))
                .ok_or_else(|| "isolated margin notional overflow".into())
        };
        let low = notional(low_atoms as i128)?;
        let high = notional(high_atoms as i128)?;
        let mut candidates = vec![low, high];
        if low == 0 && high > 0 {
            // Zero notional is special-cased by maintenance(). Also check
            // the first positive point before using bracket monotonicity.
            candidates.push(1);
        }
        for bracket in &self.brackets {
            if bracket.cap <= low || bracket.floor > high {
                continue;
            }
            candidates.push(bracket.floor.max(low));
            candidates.push((bracket.cap - 1).min(high));
        }
        let mut range: Option<(i128, i128)> = None;
        for n in candidates {
            let m = maintenance(n, &self.brackets)?;
            range = Some(range.map_or((m, m), |(lo, hi)| (lo.min(m), hi.max(m))));
        }
        range.ok_or_else(|| "empty isolated maintenance range".into())
    }
    /// Margin buffer over a no-jump segment: the observed start buffer plus
    /// the change in *isolated position equity*, minus the maintenance change
    /// from the start marks to `marks`. A joint trading-wealth delta is not
    /// an equity delta unless its isolated-wallet treatment is established.
    pub(crate) fn segment_margin(
        &self,
        contract: &PathRiskContract,
        quantity_atoms: i64,
        start_margin: PathInterval,
        start_mark: PathInterval,
        marks: PathInterval,
        equity_delta: PathInterval,
    ) -> Result<PathInterval> {
        let (start_low, start_high) = self.maintenance_range(quantity_atoms, start_mark)?;
        let (low, high) = self.maintenance_range(quantity_atoms, marks)?;
        let change = PathInterval {
            lower: contract
                .money(low.checked_sub(start_high).ok_or("maintenance overflow")?)?
                .lower,
            upper: contract
                .money(high.checked_sub(start_low).ok_or("maintenance overflow")?)?
                .upper,
        };
        sub_interval(add_interval(start_margin, equity_delta)?, change)
    }
}
impl PathRiskContract {
    pub fn validate(&self) -> Result<()> {
        self.mandate.complete()?;
        if let Some(law) = &self.isolated_margin {
            law.validate()?;
        }
        if self.money_decimals > crate::RESIDUAL_DECIMALS
            || self.initial_cash_product_atoms <= 0
            || self
                .mandate
                .expires_ns
                .is_none_or(|t| t <= self.time_origin_ns)
        {
            return Err("invalid physical path risk contract".into());
        }
        Ok(())
    }
    pub fn fingerprint(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        self.validate()?;
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).map_err(|e| e.to_string())?)
        ))
    }
    /// Money atoms of the settlement currency as an outward interval.
    pub fn money_interval(&self, atoms: i128) -> Result<PathInterval> {
        self.money(atoms)
    }
    fn money(&self, atoms: i128) -> Result<PathInterval> {
        ratio_interval(atoms, 10u128.pow(u32::from(self.money_decimals)))
    }
}

/// Explicit initial resources; absent historical resources remain unknown.
/// Only the original physical initial state can use zero consumed resources.
#[derive(Debug, Clone)]
pub struct PathRiskInitial {
    pub at_seconds: f64,
    pub quantity_atoms: i64,
    pub wealth: PathInterval,
    pub holding_age_seconds: Option<PathInterval>,
    pub exposure_atom_seconds: Option<PathInterval>,
    pub margin_buffer: Option<PathInterval>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathRiskBoundary {
    Margin,
    MaximumLoss,
    ProtectedWealth,
    AbsoluteQuantity,
    HoldingTime,
    ExposureTime,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRiskHit {
    pub boundary: PathRiskBoundary,
    /// Enclosure of the first physical hit, not a local notification time.
    pub earliest_seconds: f64,
    pub latest_seconds: f64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathRiskStatus {
    Clear,
    Hit,
    Unknown,
}
/// Sufficient physical branch resources. This state must stay inside the
/// hidden joint posterior, including failure branches. It is not an observable
/// alarm and cannot grant the controller an anticipatory cancellation right.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRiskState {
    pub contract_sha256: String,
    pub at_seconds: f64,
    /// Cursor for contiguous, verified physical time since the path origin.
    /// Advancing the model clock or restoring a legacy snapshot is not proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    covered_through_seconds: Option<f64>,
    pub quantity_atoms: i64,
    /// Absent if no starting wealth was observed. A model reward increment
    /// cannot substitute for that missing account observation.
    pub wealth: Option<PathInterval>,
    /// Even when present, wealth is only a numerical estimate after an
    /// unverified increment. Legacy snapshots cannot prove their increments.
    #[serde(default = "default_unknown_wealth")]
    pub(crate) wealth_unknown: bool,
    /// Older snapshots may contain wealth hits derived from unverified
    /// numerical increments. Keep those records without certifying them.
    #[serde(default)]
    wealth_hit_history_verified: bool,
    pub holding_age_seconds: Option<PathInterval>,
    pub exposure_atom_seconds: Option<PathInterval>,
    pub margin_buffer: Option<PathInterval>,
    /// Lower bound from known endpoints only; no drawdown preference is added.
    /// Legacy snapshots with unverified wealth history cannot certify it.
    pub peak_wealth_lower: Option<f64>,
    /// Upper bound on the path minimum from known margin observations only.
    pub minimum_margin_upper: Option<f64>,
    pub first_hits: Vec<PathRiskHit>,
    /// No implemented whole-interval crossing enclosure exists for diffusion.
    /// Refining an endpoint discretization never clears this latch.
    pub continuous_path_unknown: bool,
    pub boundary_unknown: bool,
    pub history_unknown: bool,
    /// Verified physical-coordinate tube carried across continuous segments.
    /// A jump without certified reset transport invalidates this support.
    pub(crate) physical_coordinate_tube: Option<Vec<PathInterval>>,
    pub(crate) physical_coordinate_reference: Option<Vec<f64>>,
    pub(crate) physical_coordinate_tube_unknown: bool,
}

// Exact integer conversion is proved from its significant bit count, without
// a saturating float-to-integer roundtrip. Nonrepresentable integers get an
// outward one-ULP envelope, including i128::MAX/u128::MAX.
pub(crate) fn integer_interval(value: i128) -> PathInterval {
    let magnitude = unsigned_interval(value.unsigned_abs());
    if value < 0 {
        PathInterval {
            lower: -magnitude.upper,
            upper: -magnitude.lower,
        }
    } else {
        magnitude
    }
}
fn unsigned_interval(value: u128) -> PathInterval {
    let f = value as f64;
    if value == 0 || 128 - value.leading_zeros() - value.trailing_zeros() <= 53 {
        PathInterval::point(f)
    } else {
        PathInterval {
            lower: f.next_down(),
            upper: f.next_up(),
        }
    }
}
fn unsigned_ratio_interval(numerator: u128, denominator: u128) -> Result<PathInterval> {
    if denominator == 0 {
        return Err("zero path resource denominator".into());
    }
    if numerator == 0 {
        return Ok(PathInterval::point(0.0));
    }
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let n = numerator / a;
    let d = denominator / a;
    // A reduced dyadic rational with <=53 significant numerator bits has an
    // exact binary64 representation at these integer scales.
    if d.is_power_of_two() && 128 - n.leading_zeros() - n.trailing_zeros() <= 53 {
        return Ok(PathInterval::point(n as f64 / d as f64));
    }
    unsigned_interval(numerator).div_positive(unsigned_interval(denominator))
}
fn ratio_interval(numerator: i128, denominator: u128) -> Result<PathInterval> {
    let magnitude = unsigned_ratio_interval(numerator.unsigned_abs(), denominator)?;
    Ok(if numerator < 0 {
        PathInterval {
            lower: -magnitude.upper,
            upper: -magnitude.lower,
        }
    } else {
        magnitude
    })
}
// TwoSum's residual is exact for finite sums of binary64 values. A zero
// residual proves a point sum exact; uncertain intervals still round outward.
pub(crate) fn add_interval(a: PathInterval, b: PathInterval) -> Result<PathInterval> {
    a.validate()?;
    b.validate()?;
    if a.lower == a.upper && b.lower == b.upper {
        let sum = a.lower + b.lower;
        if sum.is_finite() {
            let vb = sum - a.lower;
            let residual = (a.lower - (sum - vb)) + (b.lower - vb);
            if residual == 0.0 {
                return Ok(PathInterval::point(sum));
            }
        }
    }
    a.add(b)
}
pub(crate) fn sub_interval(a: PathInterval, b: PathInterval) -> Result<PathInterval> {
    add_interval(
        a,
        PathInterval {
            lower: -b.upper,
            upper: -b.lower,
        },
    )
}
pub(crate) fn mul_interval(a: PathInterval, b: PathInterval) -> Result<PathInterval> {
    a.validate()?;
    b.validate()?;
    if a.lower == a.upper && b.lower == b.upper {
        fn parts(value: f64) -> (u128, i32) {
            let bits = value.abs().to_bits();
            let exponent = ((bits >> 52) & 0x7ff) as i32;
            let fraction = bits & ((1u64 << 52) - 1);
            if exponent == 0 {
                (u128::from(fraction), -1074)
            } else {
                (u128::from(fraction | (1u64 << 52)), exponent - 1023 - 52)
            }
        }
        let (am, ae) = parts(a.lower);
        let (bm, be) = parts(b.lower);
        let product = am * bm; // at most 106 bits
        if product == 0 {
            return Ok(PathInterval::point(0.0));
        }
        let significant_bits = 128 - product.leading_zeros() - product.trailing_zeros();
        let exponent = ae + be + product.trailing_zeros() as i32;
        if significant_bits <= 53
            && exponent >= -1074
            && exponent + significant_bits as i32 - 1 <= 1023
        {
            return Ok(PathInterval::point(a.lower * b.lower));
        }
    }
    a.mul(b)
}
fn nonnegative_interval(value: PathInterval) -> Result<()> {
    value.validate()?;
    if value.lower < 0.0 {
        return Err("negative physical path resource".into());
    }
    Ok(())
}
impl PathRiskState {
    pub fn new(contract: &PathRiskContract, initial: PathRiskInitial) -> Result<Self> {
        let mut state = Self {
            contract_sha256: contract.fingerprint()?,
            at_seconds: initial.at_seconds,
            covered_through_seconds: (initial.at_seconds == 0.0).then_some(0.0),
            quantity_atoms: initial.quantity_atoms,
            wealth: Some(initial.wealth),
            wealth_unknown: false,
            wealth_hit_history_verified: true,
            holding_age_seconds: initial.holding_age_seconds,
            exposure_atom_seconds: initial.exposure_atom_seconds,
            margin_buffer: initial.margin_buffer,
            peak_wealth_lower: Some(initial.wealth.lower),
            minimum_margin_upper: initial.margin_buffer.map(|m| m.upper),
            first_hits: Vec::new(),
            continuous_path_unknown: false,
            boundary_unknown: initial.margin_buffer.is_none()
                || initial.holding_age_seconds.is_none()
                || initial.exposure_atom_seconds.is_none(),
            history_unknown: initial.at_seconds > 0.0,
            physical_coordinate_tube: None,
            physical_coordinate_reference: None,
            physical_coordinate_tube_unknown: initial.at_seconds > 0.0,
        };
        state.validate(contract)?;
        state.check_boundaries(contract, 0.0)?;
        Ok(state)
    }
    /// Seed a branch from its modeled position, without claiming any account
    /// resources or covered history. This is not an account observation.
    pub(crate) fn without_account(
        contract: &PathRiskContract,
        at_seconds: f64,
        quantity_atoms: i64,
    ) -> Result<Self> {
        let state = Self {
            contract_sha256: contract.fingerprint()?,
            at_seconds,
            covered_through_seconds: None,
            quantity_atoms,
            wealth: None,
            wealth_unknown: true,
            wealth_hit_history_verified: false,
            holding_age_seconds: None,
            exposure_atom_seconds: None,
            margin_buffer: None,
            peak_wealth_lower: None,
            minimum_margin_upper: None,
            first_hits: Vec::new(),
            continuous_path_unknown: true,
            boundary_unknown: true,
            history_unknown: true,
            physical_coordinate_tube: None,
            physical_coordinate_reference: None,
            physical_coordinate_tube_unknown: true,
        };
        state.validate(contract)?;
        Ok(state)
    }
    pub fn validate(&self, contract: &PathRiskContract) -> Result<()> {
        if self.contract_sha256 != contract.fingerprint()?
            || !self.at_seconds.is_finite()
            || self.at_seconds < 0.0
            || self
                .covered_through_seconds
                .is_some_and(|end| !end.is_finite() || end < 0.0 || end > self.at_seconds)
            || self.peak_wealth_lower.is_some_and(|peak| !peak.is_finite())
            || self.wealth.is_some() != self.peak_wealth_lower.is_some()
            || (!self.wealth_unknown
                && !matches!((self.wealth, self.peak_wealth_lower),
                    (Some(wealth), Some(peak)) if peak >= wealth.lower))
            || self.minimum_margin_upper.is_some_and(|m| !m.is_finite())
        {
            return Err("physical path risk state/contract mismatch".into());
        }
        if let Some(wealth) = self.wealth {
            wealth.validate()?;
        }
        if let Some(tube) = &self.physical_coordinate_tube {
            if tube.is_empty() || self.physical_coordinate_tube_unknown {
                return Err("invalid carried physical coordinate tube".into());
            }
            for coordinate in tube {
                coordinate.validate()?;
            }
            if self
                .physical_coordinate_reference
                .as_ref()
                .is_none_or(|reference| {
                    reference.len() != tube.len()
                        || reference.iter().any(|value| !value.is_finite())
                })
            {
                return Err("physical coordinate tube lacks its numerical reference".into());
            }
        } else if self.physical_coordinate_reference.is_some() {
            return Err("physical coordinate reference lacks a verified tube".into());
        }
        if let Some(margin) = self.margin_buffer {
            margin.validate()?;
        }
        for value in [self.holding_age_seconds, self.exposure_atom_seconds]
            .into_iter()
            .flatten()
        {
            nonnegative_interval(value)?;
        }
        if self.quantity_atoms == 0
            && self.holding_age_seconds != Some(PathInterval::point(0.0))
            && !(self.holding_age_seconds.is_none()
                && self.wealth.is_none()
                && self.history_unknown)
        {
            return Err("flat physical position has nonzero/unknown holding age".into());
        }
        for (index, hit) in self.first_hits.iter().enumerate() {
            if !hit.earliest_seconds.is_finite()
                || !hit.latest_seconds.is_finite()
                || hit.earliest_seconds < 0.0
                || hit.earliest_seconds > hit.latest_seconds
                || hit.latest_seconds > self.at_seconds
                || self.first_hits[..index]
                    .iter()
                    .any(|old| old.boundary == hit.boundary)
            {
                return Err("invalid physical first-hit enclosure".into());
            }
        }
        Ok(())
    }
    fn has_covered_clock(&self) -> bool {
        self.at_seconds.is_finite() && self.covered_through_seconds == Some(self.at_seconds)
    }
    pub(crate) fn has_physical_coordinate_support(&self) -> bool {
        // A point seed is only available at the origin. At positive times a
        // numerical coordinate alone cannot stand in for a propagated tube.
        !self.physical_coordinate_tube_unknown
            && (self.at_seconds == 0.0 || self.physical_coordinate_tube.is_some())
    }
    fn resources_clear(&self) -> bool {
        self.first_hits.is_empty()
            && !self.continuous_path_unknown
            && !self.boundary_unknown
            && !self.wealth_unknown
            && self.wealth.is_some()
            && self.peak_wealth_lower.is_some()
            && !self.history_unknown
            && self.has_physical_coordinate_support()
            && self.holding_age_seconds.is_some()
            && self.exposure_atom_seconds.is_some()
            && self.margin_buffer.is_some_and(|margin| margin.lower > 0.0)
    }
    /// `Clear` covers the branch prefix only. Terminal policy and support
    /// completeness are separate obligations of the same-kernel traversal.
    pub fn status(&self) -> PathRiskStatus {
        if self.first_hits.iter().any(|hit| {
            self.wealth_hit_history_verified
                || !matches!(
                    hit.boundary,
                    PathRiskBoundary::MaximumLoss | PathRiskBoundary::ProtectedWealth
                )
        }) {
            PathRiskStatus::Hit
        } else if !self.has_covered_clock() || !self.resources_clear() {
            PathRiskStatus::Unknown
        } else {
            PathRiskStatus::Clear
        }
    }
    fn latch(&mut self, boundary: PathRiskBoundary, earliest_seconds: f64) {
        if !self.first_hits.iter().any(|hit| hit.boundary == boundary) {
            self.first_hits.push(PathRiskHit {
                boundary,
                earliest_seconds,
                latest_seconds: self.at_seconds,
            });
        }
    }
    fn upper_boundary(
        &mut self,
        boundary: PathRiskBoundary,
        value: PathInterval,
        limit: PathInterval,
        inclusive: bool,
        earliest: f64,
    ) {
        let hit = if inclusive {
            value.lower >= limit.upper
        } else {
            value.lower > limit.upper
        };
        let clear = if inclusive {
            value.upper < limit.lower
        } else {
            value.upper <= limit.lower
        };
        if hit {
            self.latch(boundary, earliest);
        } else if !clear {
            self.boundary_unknown = true;
        }
    }
    fn check_boundaries(&mut self, contract: &PathRiskContract, resource_start: f64) -> Result<()> {
        let earliest =
            if self.history_unknown || self.continuous_path_unknown || self.boundary_unknown {
                0.0
            } else {
                resource_start
            };
        if let Some(wealth) = self.wealth.filter(|_| !self.wealth_unknown) {
            let loss = sub_interval(contract.money(contract.initial_cash_product_atoms)?, wealth)?;
            self.upper_boundary(
                PathRiskBoundary::MaximumLoss,
                loss,
                contract.money(contract.mandate.maximum_loss_product_atoms)?,
                false,
                earliest,
            );
            let shortfall = sub_interval(
                contract.money(contract.mandate.protected_product_atoms)?,
                wealth,
            )?;
            self.upper_boundary(
                PathRiskBoundary::ProtectedWealth,
                shortfall,
                PathInterval::point(0.0),
                false,
                earliest,
            );
        }
        if let Some(margin) = self.margin_buffer {
            if margin.upper <= 0.0 {
                self.latch(PathRiskBoundary::Margin, earliest);
            } else if margin.lower <= 0.0 {
                self.boundary_unknown = true;
            }
        }
        if i128::from(self.quantity_atoms).abs()
            > i128::from(contract.mandate.max_absolute_quantity_atoms)
        {
            self.latch(
                PathRiskBoundary::AbsoluteQuantity,
                if self.history_unknown || self.boundary_unknown {
                    0.0
                } else {
                    self.at_seconds
                },
            );
        }
        if let Some(age) = self.holding_age_seconds {
            let limit = unsigned_ratio_interval(
                u128::from(
                    contract
                        .mandate
                        .max_holding_ns
                        .ok_or("missing holding limit")?,
                ),
                1_000_000_000,
            )?;
            self.upper_boundary(
                PathRiskBoundary::HoldingTime,
                age,
                limit,
                false,
                if self.history_unknown || self.boundary_unknown {
                    0.0
                } else {
                    resource_start
                },
            );
        }
        if let Some(exposure) = self.exposure_atom_seconds {
            let limit = unsigned_ratio_interval(
                contract
                    .mandate
                    .max_exposure_atom_ns
                    .ok_or("missing exposure limit")?,
                1_000_000_000,
            )?;
            self.upper_boundary(
                PathRiskBoundary::ExposureTime,
                exposure,
                limit,
                true,
                if self.history_unknown || self.boundary_unknown {
                    0.0
                } else {
                    resource_start
                },
            );
        }
        Ok(())
    }
    fn advance_resource_clock(&mut self, end_seconds: f64) -> Result<()> {
        if !end_seconds.is_finite() || end_seconds < self.at_seconds {
            return Err("physical path time moved backwards".into());
        }
        let dt = sub_interval(
            PathInterval::point(end_seconds),
            PathInterval::point(self.at_seconds),
        )?;
        if self.quantity_atoms != 0 && end_seconds > self.at_seconds {
            if let Some(age) = self.holding_age_seconds {
                self.holding_age_seconds = Some(add_interval(age, dt)?);
            }
            if let Some(exposure) = self.exposure_atom_seconds {
                self.exposure_atom_seconds = Some(add_interval(
                    exposure,
                    mul_interval(integer_interval(i128::from(self.quantity_atoms).abs()), dt)?,
                )?);
            }
        }
        self.at_seconds = end_seconds;
        Ok(())
    }
    /// Consume an analytic whole-path enclosure from the actual joint flow.
    /// The witness is bound to the entire initial physical resource state;
    /// it cannot certify a segment after a jump, resource reset, or prior
    /// endpoint-only advance. Existing unknown history and hits are retained.
    pub fn advance_enclosed_segment(
        &mut self,
        contract: &PathRiskContract,
        enclosure: &crate::joint::wealth::DeterministicPathEnclosure,
    ) -> Result<()> {
        self.validate(contract)?;
        if self.wealth.is_none() || !enclosure.matches(self) {
            return Err("deterministic path proof does not bind the initial resources".into());
        }
        let start = self.at_seconds;
        let mut next = self.clone();
        next.continuous_path_unknown |= !self.has_covered_clock();
        next.advance_resource_clock(enclosure.end_seconds())?;
        next.set_wealth(enclosure.endpoint_wealth());
        next.physical_coordinate_tube = Some(enclosure.endpoint_coordinates().to_vec());
        next.physical_coordinate_reference = Some(enclosure.numerical_endpoint().to_vec());
        next.margin_buffer = enclosure.endpoint_margin();
        if let Some(path) = enclosure.whole_path_margin() {
            // A definite hit on this segment does not rule out an earlier
            // hit on an uncovered prefix.
            if path.upper <= 0.0 {
                let earliest = if self.status() == PathRiskStatus::Clear {
                    start
                } else {
                    0.0
                };
                next.latch(PathRiskBoundary::Margin, earliest);
            } else if path.lower <= 0.0 {
                next.boundary_unknown = true;
            }
            next.minimum_margin_upper = Some(
                next.minimum_margin_upper
                    .map_or(path.upper, |old| old.min(path.upper)),
            );
        }
        if next.at_seconds > start
            && (enclosure.whole_path_margin().is_none() || next.margin_buffer.is_none())
        {
            // A physical wealth tube cannot substitute for an account margin
            // path law. An initial observation does not certify a positive interval.
            next.continuous_path_unknown = true;
        }
        if let Some(margin) = next.margin_buffer {
            next.minimum_margin_upper = Some(
                next.minimum_margin_upper
                    .map_or(margin.upper, |old| old.min(margin.upper)),
            );
        }
        next.check_boundaries(contract, start)?;
        if !next.wealth_unknown {
            let path_wealth = enclosure.whole_path_wealth();
            let floor = contract.money(contract.mandate.protected_product_atoms)?;
            let loss_floor = sub_interval(
                contract.money(contract.initial_cash_product_atoms)?,
                contract.money(contract.mandate.maximum_loss_product_atoms)?,
            )?;
            // Check the whole verified tube, including excursions between safe
            // endpoints. A possible crossing remains Unknown unless an endpoint
            // or another independent enclosure proves the hit.
            if path_wealth.lower < floor.upper || path_wealth.lower < loss_floor.upper {
                next.boundary_unknown = true;
            }
        }
        if self.status() == PathRiskStatus::Clear && next.resources_clear() {
            next.covered_through_seconds = Some(next.at_seconds);
        }
        next.validate(contract)?;
        *self = next;
        Ok(())
    }
    /// Advance a no-physical-jump segment. Quantity is constant on this
    /// segment; hidden fills must split it through `apply_physical_jump`.
    /// The wealth delta is the existing self-financing joint reward, including
    /// mark motion/funding exactly once. It is only an endpoint enclosure.
    pub fn advance_segment(
        &mut self,
        contract: &PathRiskContract,
        end_seconds: f64,
        wealth_delta: PathInterval,
    ) -> Result<()> {
        self.validate(contract)?;
        wealth_delta.validate()?;
        let start = self.at_seconds;
        let mut next = self.clone();
        next.advance_resource_clock(end_seconds)?;
        if let Some(wealth) = next.wealth {
            next.set_wealth(add_interval(wealth, wealth_delta)?);
        }
        next.continuous_path_unknown |= !self.has_covered_clock();
        if end_seconds > start {
            next.continuous_path_unknown = true;
            next.invalidate_physical_coordinates();
            next.margin_buffer = None;
        } else if wealth_delta != PathInterval::point(0.0) {
            // Nontrivial instantaneous wealth changes must use the physical
            // jump path. Do not carry pre-change margin or coordinates into
            // a subsequent proof from this endpoint-only update.
            next.boundary_unknown = true;
            next.margin_buffer = None;
            next.invalidate_physical_coordinates();
        }
        next.check_boundaries(contract, start)?;
        next.validate(contract)?;
        *self = next;
        Ok(())
    }
    fn set_wealth(&mut self, wealth: PathInterval) {
        self.wealth = Some(wealth);
        if !self.wealth_unknown {
            self.peak_wealth_lower = Some(
                self.peak_wealth_lower
                    .map_or(wealth.lower, |peak| peak.max(wealth.lower)),
            );
        }
    }
    /// A numerical increment without a verified enclosure cannot support
    /// later wealth-boundary conclusions, even after a new coordinate tube.
    pub(crate) fn mark_wealth_unknown(&mut self) {
        self.wealth_unknown = true;
    }
    pub(crate) fn invalidate_physical_coordinates(&mut self) {
        self.physical_coordinate_tube = None;
        self.physical_coordinate_reference = None;
        self.physical_coordinate_tube_unknown = true;
    }
    /// A physical fill/fee/funding/liquidation/ADL/cash jump. Delivery of its
    /// private notification must not call this again. Losses are retained even
    /// after recovery, and a nonzero sign change does not restart holding age.
    /// Margin must come from the account margin law, never economic cash.
    pub fn apply_physical_jump(
        &mut self,
        contract: &PathRiskContract,
        new_quantity_atoms: i64,
        wealth_delta: PathInterval,
        margin_buffer: Option<PathInterval>,
    ) -> Result<()> {
        self.validate(contract)?;
        wealth_delta.validate()?;
        if let Some(margin) = margin_buffer {
            margin.validate()?;
        }
        let mut next = self.clone();
        next.continuous_path_unknown |= !self.has_covered_clock();
        if new_quantity_atoms == 0 || next.quantity_atoms == 0 {
            next.holding_age_seconds = Some(PathInterval::point(0.0));
        }
        next.quantity_atoms = new_quantity_atoms;
        next.invalidate_physical_coordinates();
        if let Some(wealth) = next.wealth {
            next.set_wealth(add_interval(wealth, wealth_delta)?);
        }
        next.margin_buffer = margin_buffer;
        if margin_buffer.is_none() {
            next.boundary_unknown = true;
        }
        if let Some(margin) = margin_buffer {
            next.minimum_margin_upper = Some(
                next.minimum_margin_upper
                    .map_or(margin.upper, |old| old.min(margin.upper)),
            );
        }
        next.check_boundaries(contract, next.at_seconds)?;
        next.validate(contract)?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod path_risk_tests {
    use super::*;

    fn contract() -> PathRiskContract {
        PathRiskContract {
            mandate: RiskMandate {
                capital_product_atoms: 10_000,
                protected_product_atoms: 8_000,
                maximum_loss_product_atoms: 2_000,
                max_absolute_quantity_atoms: 10,
                experiment_loss_product_atoms: 0,
                provenance: "fixed resource invariant input; no trading authorization".into(),
                expires_ns: Some(100_000_000_000),
                quote_sides: Some(QuoteSides {
                    bid: true,
                    ask: true,
                }),
                max_gross_quantity_atoms: Some(10),
                max_holding_ns: Some(1_000_000_000),
                max_exposure_atom_ns: Some(5_000_000_000),
                exit_policy: Some("fixed resource invariant input".into()),
            },
            time_origin_ns: 0,
            initial_cash_product_atoms: 10_000,
            money_decimals: 2,
            isolated_margin: None,
        }
    }
    fn initial() -> PathRiskInitial {
        PathRiskInitial {
            at_seconds: 0.0,
            quantity_atoms: 0,
            wealth: PathInterval::point(100.0),
            holding_age_seconds: Some(PathInterval::point(0.0)),
            exposure_atom_seconds: Some(PathInterval::point(0.0)),
            margin_buffer: Some(PathInterval::point(20.0)),
        }
    }
    #[test]
    fn physical_loss_and_margin_hits_survive_recovery() {
        let c = contract();
        let mut s = PathRiskState::new(&c, initial()).unwrap();
        assert_eq!(s.status(), PathRiskStatus::Clear);
        s.apply_physical_jump(
            &c,
            0,
            PathInterval::point(-30.0),
            Some(PathInterval::point(-1.0)),
        )
        .unwrap();
        assert!(
            s.first_hits
                .iter()
                .any(|h| h.boundary == PathRiskBoundary::MaximumLoss)
        );
        assert!(
            s.first_hits
                .iter()
                .any(|h| h.boundary == PathRiskBoundary::Margin)
        );
        let hits = s.first_hits.clone();
        s.apply_physical_jump(
            &c,
            0,
            PathInterval::point(30.0),
            Some(PathInterval::point(20.0)),
        )
        .unwrap();
        assert_eq!(s.first_hits, hits);
        assert_eq!(s.status(), PathRiskStatus::Hit);
        assert_eq!(s.minimum_margin_upper, Some(-1.0));
    }
    #[test]
    fn holding_and_exposure_follow_physical_quantity_and_never_refund() {
        let c = contract();
        let mut s = PathRiskState::new(&c, initial()).unwrap();
        s.apply_physical_jump(&c, 3, PathInterval::point(0.0), None)
            .unwrap();
        s.advance_segment(&c, 0.5, PathInterval::point(0.0))
            .unwrap();
        let age = s.holding_age_seconds;
        s.apply_physical_jump(&c, -3, PathInterval::point(0.0), None)
            .unwrap();
        assert_eq!(s.holding_age_seconds, age);
        s.advance_segment(&c, 2.0, PathInterval::point(0.0))
            .unwrap();
        assert!(
            s.first_hits
                .iter()
                .any(|h| h.boundary == PathRiskBoundary::HoldingTime)
        );
        assert!(
            s.first_hits
                .iter()
                .any(|h| h.boundary == PathRiskBoundary::ExposureTime)
        );
        let exposure = s.exposure_atom_seconds.unwrap();
        assert!(exposure.lower <= 6.0 && exposure.upper >= 6.0);
        s.apply_physical_jump(&c, 0, PathInterval::point(0.0), None)
            .unwrap();
        assert_eq!(s.holding_age_seconds, Some(PathInterval::point(0.0)));
        assert_eq!(s.exposure_atom_seconds, Some(exposure));
        assert_eq!(s.status(), PathRiskStatus::Hit);
    }
    #[test]
    fn safe_endpoints_and_later_margin_observation_do_not_clear_unknown() {
        let c = contract();
        let mut s = PathRiskState::new(&c, initial()).unwrap();
        s.advance_segment(&c, 0.5, PathInterval::point(0.0))
            .unwrap();
        s.apply_physical_jump(
            &c,
            0,
            PathInterval::point(0.0),
            Some(PathInterval::point(20.0)),
        )
        .unwrap();
        assert_eq!(s.status(), PathRiskStatus::Unknown);
        assert!(s.continuous_path_unknown);
        let mut unknown = initial();
        unknown.margin_buffer = None;
        let mut s = PathRiskState::new(&c, unknown).unwrap();
        s.apply_physical_jump(
            &c,
            0,
            PathInterval::point(0.0),
            Some(PathInterval::point(20.0)),
        )
        .unwrap();
        assert_eq!(s.status(), PathRiskStatus::Unknown);
    }
    #[test]
    fn resource_identity_and_failed_updates_are_transactional() {
        let c = contract();
        let mut s = PathRiskState::new(&c, initial()).unwrap();
        let before = s.clone();
        assert!(
            s.advance_segment(&c, -1.0, PathInterval::point(0.0))
                .is_err()
        );
        assert_eq!(s, before);
        let mut changed = c.clone();
        changed.mandate.max_holding_ns = Some(2_000_000_000);
        assert!(
            s.apply_physical_jump(&changed, 1, PathInterval::point(0.0), None)
                .is_err()
        );
        assert_eq!(s, before);
        let decoded: PathRiskState =
            serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(decoded, s);
        decoded.validate(&c).unwrap();
        assert!(integer_interval(i128::MAX).upper > i128::MAX as f64);
        assert!(unsigned_interval(u128::MAX).upper > u128::MAX as f64);
    }

    fn stationary_flow() -> crate::joint::belief_qvi::FlowSpec {
        use crate::joint::belief_qvi::{Affine, FlowSpec};
        let zero = Affine {
            intercept: 0.0,
            coefficients: vec![0.0],
            nonlinear: Vec::new(),
        };
        FlowSpec {
            scheduled: None,
            id: "fixed deterministic coefficient invariant".into(),
            hidden_rates: vec![vec![zero.clone()]],
            hidden_wealth: vec![vec![zero.clone()]],
            drift: vec![zero.clone()],
            variance: vec![zero.clone()],
            factors: Vec::new(),
            wealth_rate: vec![zero],
            observations: Vec::new(),
        }
    }
    fn prove(
        contract: &PathRiskContract,
        flow: &crate::joint::belief_qvi::FlowSpec,
        state: &PathRiskState,
        end: f64,
    ) -> Option<crate::joint::wealth::DeterministicPathEnclosure> {
        crate::joint::wealth::enclose_deterministic_path(
            crate::joint::wealth::DeterministicPathInput {
                flow,
                coordinates: &[100.0],
                physical_axis_start: 0,
                hidden: 0,
                inventory_lots: state.quantity_atoms,
                lot_atoms: 1,
                mark_wealth: Some(&crate::joint::belief_qvi::JointMarkWealth {
                    mark_axis: 0,
                    tick_lot_value: 1.0,
                }),
                initial: state,
                end_seconds: end,
                contract: Some(contract),
            },
        )
        .unwrap()
    }
    #[test]
    fn stationary_whole_path_proof_preserves_clear_and_exact_resource_boundaries() {
        let mut c = contract();
        c.isolated_margin = Some(IsolatedMarginLaw {
            brackets: vec![Bracket {
                floor: 0,
                cap: 10_000,
                rate_numerator: 1,
                rate_denominator: 100,
                cumulative: 0,
            }],
            price_atoms_per_tick: 1,
            notional_multiplier: 1,
        });
        let flow = stationary_flow();
        let mut i = initial();
        i.wealth = PathInterval::point(80.0); // exactly the authorized loss/floor
        i.quantity_atoms = 1;
        let mut s = PathRiskState::new(&c, i.clone()).unwrap();
        assert_eq!(s.status(), PathRiskStatus::Clear);
        let proof = prove(&c, &flow, &s, 1.0).unwrap();
        s.advance_enclosed_segment(&c, &proof).unwrap();
        assert_eq!(s.status(), PathRiskStatus::Clear);
        assert_eq!(s.holding_age_seconds, Some(PathInterval::point(1.0)));
        assert_eq!(s.exposure_atom_seconds, Some(PathInterval::point(1.0)));
        assert!(!s.continuous_path_unknown);
        i.quantity_atoms = 5;
        let mut s = PathRiskState::new(&c, i).unwrap();
        let proof = prove(&c, &flow, &s, 1.0).unwrap();
        s.advance_enclosed_segment(&c, &proof).unwrap();
        assert_eq!(s.exposure_atom_seconds, Some(PathInterval::point(5.0)));
        assert_eq!(s.first_hits.len(), 1);
        assert_eq!(s.first_hits[0].boundary, PathRiskBoundary::ExposureTime);
    }
    #[test]
    fn deterministic_witness_requires_global_coefficients_and_original_resources() {
        let c = contract();
        let s = PathRiskState::new(&c, initial()).unwrap();
        let flow = stationary_flow();
        let proof = prove(&c, &flow, &s, 1.0).unwrap();
        let mut changed = s.clone();
        changed
            .apply_physical_jump(&c, 0, PathInterval::point(-1.0), None)
            .unwrap();
        let before = changed.clone();
        assert!(changed.advance_enclosed_segment(&c, &proof).is_err());
        assert_eq!(changed, before);
        let mut unknown = s.clone();
        unknown
            .advance_segment(&c, 0.5, PathInterval::point(0.0))
            .unwrap();
        assert!(prove(&c, &flow, &unknown, 1.0).is_none());
        assert_eq!(unknown.status(), PathRiskStatus::Unknown);
        let mut diffusion = flow.clone();
        diffusion.variance[0].intercept = -100.0;
        diffusion.variance[0].coefficients[0] = 1.0;
        assert_eq!(diffusion.variance[0].at(&[100.0]).unwrap(), 0.0);
        assert!(prove(&c, &diffusion, &s, 1.0).is_none());
        let mut cash = flow;
        cash.drift[0].intercept = 1.0;
        cash.wealth_rate[0].coefficients[0] = 1.0;
        // The model supplies a deterministic clock and a cash rate of
        // 100 + t. The wealth tube must cover its exact integral, 100.5.
        let cash_witness = prove(&c, &cash, &s, 1.0).unwrap();
        let endpoint = cash_witness.endpoint_wealth();
        assert!(endpoint.lower <= 200.5 && endpoint.upper >= 200.5);
        assert!(cash_witness.endpoint_margin().is_none());
    }
    #[test]
    fn affine_wealth_crossing_is_retained_and_does_not_prove_margin() {
        let c = contract();
        let mut i = initial();
        i.quantity_atoms = 1;
        let mut s = PathRiskState::new(&c, i).unwrap();
        let mut flow = stationary_flow();
        flow.drift[0].intercept = -25.0;
        let proof = prove(&c, &flow, &s, 1.0).unwrap();
        s.advance_enclosed_segment(&c, &proof).unwrap();
        assert_eq!(s.wealth, Some(PathInterval::point(75.0)));
        assert!(
            s.first_hits
                .iter()
                .any(|h| h.boundary == PathRiskBoundary::MaximumLoss)
        );
        assert!(s.margin_buffer.is_none());
        assert!(s.continuous_path_unknown);
        assert_eq!(s.status(), PathRiskStatus::Hit);
    }
}
