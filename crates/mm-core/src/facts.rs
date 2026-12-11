//! Protocol-independent canonical market facts. Adapter validation supplies
//! venue-specific sequence/checksum evidence; it cannot silently change epochs.
use crate::{Result, Units};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
/// Public market funding forecast, never a settled account cash flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingForecast {
    pub rate_atoms: i128,
    pub rate_scale: u8,
    pub next_funding_ms: u64,
    pub event_ms: u64,
    pub receive_ns: u64,
}

/// A Learner prediction of one regular settlement under the observed
/// calendar: the venue's next settlement or one of the regular ones after
/// it (`target_ms`). Never booked.
pub struct LocalFundingPrediction {
    pub target_ms: u64,
    /// Support: the prediction interval hulled with the point.
    pub rate: crate::control::interval::Interval,
    /// Conditional mean of the settled rate (the point law).
    pub point_rate: f64,
    /// Estimated settlement cash in money per long lot. Conditional entries
    /// use matched observations of position, settlement Mark and rate.
    pub cash: SettlementCash,
    /// Weight of the matched settlements in `point_rate`; 0 is the venue's
    /// forecast alone (the prior).
    pub point_data_weight: f64,
    pub evidence_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettlementCash {
    pub per_long_lot: f64,
    pub conditional_per_long_lot: BTreeMap<i64, f64>,
}

impl SettlementCash {

    pub fn validate(&self) -> Result<()> {
        if !self.per_long_lot.is_finite() || self.conditional_per_long_lot.iter()
            .any(|(&lots, value)| !value.is_finite() || !self.at(lots).is_finite())
        {
            return Err("invalid conditional Funding cash".into());
        }
        Ok(())
    }

    pub fn at(&self, lots: i64) -> f64 {
        lots as f64 * self.conditional_per_long_lot.get(&lots).copied().unwrap_or(self.per_long_lot)
    }
}

impl FundingForecast {
    /// The forecast rate rounded to binary64.
    pub fn rate(&self) -> f64 {
        self.rate_atoms as f64 / 10_f64.powi(i32::from(self.rate_scale))
    }

    /// Time from the forecast's event to its settlement, ms.
    pub fn lead_ms(&self) -> Option<u64> {
        self.next_funding_ms.checked_sub(self.event_ms)
    }

    pub fn rate_interval(&self) -> Result<crate::control::interval::Interval> {
        use crate::control::interval::Interval;
        let denominator = 10_i128.checked_pow(u32::from(self.rate_scale))
            .ok_or("Funding rate scale overflow")?;
        Interval::from_integer(self.rate_atoms).div_positive(Interval::from_integer(denominator))
    }
}
/// Descriptive evidence from one bounded venue funding history read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingHistory {
    /// Symbol-specific adjustment published by fundingInfo at this recovery cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_interval_ms: Option<u64>,
    /// The symbol's Funding rate floor and cap in `SETTLED_FUNDING_RATE_SCALE`
    /// atoms, as fundingInfo published them at this recovery cut
    /// (adjustedFundingRateFloor, adjustedFundingRateCap). None when the
    /// venue published no adjustment for the symbol: the standard bounds of
    /// the venue's rules apply (`standard_funding_rate_bounds`), confirmed
    /// against the settled and forecast rates before use.
    #[serde(deserialize_with = "Option::deserialize")]
    pub adjusted_rate_bounds: Option<(i128, i128)>,
    pub since_ms: u64,
    pub requested_end_ms: u64,
    pub complete: bool,
    pub regular: Option<FundingRateRange>,
    pub special: Option<FundingRateRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_regular: Option<FundingSettlementObservation>,
}

impl FundingHistory {
    /// The support of a settled rate the venue's rules allow: the adjusted
    /// floor and cap fundingInfo published for the symbol, or else the
    /// standard bounds (`standard_funding_rate_bounds`).
    pub fn rate_bounds(&self, contract: &crate::contracts::Contract) -> Option<crate::control::interval::Interval> {
        use crate::control::interval::Interval;
        match self.adjusted_rate_bounds {
            Some((floor, cap)) => {
                let scale = Interval::from_integer(10_i128.checked_pow(u32::from(SETTLED_FUNDING_RATE_SCALE))?);
                Some(Interval::from_integer(floor).div_positive(scale).ok()?
                    .hull(Interval::from_integer(cap).div_positive(scale).ok()?))
            }
            None => standard_funding_rate_bounds(contract),
        }
    }

    /// Advance the regular calendar from its latest regular settlement.
    /// Special settlements are retained separately and do not change this
    /// cadence; an adjusted interval must still agree with the observed one.
    pub fn following_regular_settlement_ms(&self, next_ms: u64) -> Option<u64> {
        if !self.complete {
            return None;
        }
        let interval = next_ms.checked_sub(self.latest_regular?.settlement_ms)?;
        if interval == 0 || self.adjusted_interval_ms.is_some_and(|adjusted| adjusted != interval) {
            return None;
        }
        next_ms.checked_add(interval)
    }
}

/// The venue's standard Funding rate floor and cap for a contract without
/// an adjustment published by fundingInfo, as Binance's USDⓈ-M rules state
/// them ("Introduction to Binance Futures Funding Rates", §7 Step 5,
/// https://www.binance.com/en/support/faq/introduction-to-binance-futures-funding-rates-360033525031,
/// updated 2026-03-06): for the listed major symbols the cap is
/// 0.75 × the maintenance margin ratio at the maximum leverage level and the
/// floor its negative; for every other USDⓈ-M perpetual the cap and floor
/// are ±2%. Which list a symbol is on is not a fact this system reads, so
/// the support is the wider of the two rules, ±max(0.75·MMR, 2%), which
/// holds the settled rate under either. MMR at the maximum leverage level
/// is the ratio of the first leverage bracket (notional from zero: the
/// venue's brackets lower the leverage as the notional grows). Adjusted
/// bounds, when published, replace these (`FundingHistory::adjusted_rate_bounds`).
pub fn standard_funding_rate_bounds(contract: &crate::contracts::Contract) -> Option<crate::control::interval::Interval> {
    use crate::control::interval::Interval;
    let first = contract.maintenance.first().filter(|bracket| bracket.floor == 0 && bracket.rate_denominator > 0)?;
    let listed = Interval::from_integer(first.rate_numerator)
        .div_positive(Interval::from_integer(first.rate_denominator)).ok()?
        .mul(Interval::from_integer(3)).ok()?.div_positive(Interval::from_integer(4)).ok()?;
    let other = Interval::from_integer(2).div_positive(Interval::from_integer(100)).ok()?;
    let bound = listed.upper.max(other.upper);
    Interval::new(-bound, bound).ok()
}

/// Decimal places of `FundingSettlementObservation::rate_atoms`.
pub const SETTLED_FUNDING_RATE_SCALE: u8 = 18;

pub(crate) fn settled_funding_rate(rate_atoms: i128) -> Result<crate::control::interval::Interval> {
    use crate::control::interval::Interval;
    Interval::from_integer(rate_atoms)
        .div_positive(Interval::from_integer(10_i128.pow(u32::from(SETTLED_FUNDING_RATE_SCALE))))
}

/// A public settled rate in 10^-18 units. This does not book private cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingSettlementObservation {
    pub settlement_ms: u64,
    pub rate_atoms: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_price_18: Option<i128>,
}

impl FundingSettlementObservation {
    /// The settled rate: an enclosure of the exact decimal.
    pub fn rate_interval(&self) -> Result<crate::control::interval::Interval> {
        settled_funding_rate(self.rate_atoms)
    }

    /// The settled rate rounded to binary64.
    pub fn rate(&self) -> f64 {
        self.rate_atoms as f64 / 10_f64.powi(i32::from(SETTLED_FUNDING_RATE_SCALE))
    }
}

/// Exact rates in 10^-18 units. Historical extrema do not bound future rates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingRateRange {
    pub settlements: u64,
    pub minimum_rate_atoms: i128,
    pub maximum_rate_atoms: i128,
}

/// Decimal places of `OfficialMark::exact_atoms`: the finest venue decimal
/// the protocol parser accepts (`protocol::market::Exact`), so every venue
/// price is exact at this scale.
pub const MARK_EXACT_SCALE: u8 = 18;
/// Binance USDⓈ-M `<symbol>@markPrice@1s`: the exchange publishes one
/// Official Mark per second (protocol, not a tuning value).
pub const MARK_PUBLICATION_NS: u64 = 1_000_000_000;
/// The Mark stream's continuity bound: the publication due one period after
/// a Mark's event time must be received within the next period, or the
/// stream is at least a full publication behind. A Mark is current until
/// its event time plus this bound; receipts this far apart leave at least
/// one publication unreceived.
pub const MARK_CONTINUITY_NS: u64 = 2 * MARK_PUBLICATION_NS;

/// The venue's precision below one instrument price atom:
/// `numerator / 10^scale` atoms, in [−½, ½) atom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubAtoms {
    pub numerator: i64,
    pub scale: u8,
}

/// The venue price `price_atoms + residual` in units of
/// 10^-`MARK_EXACT_SCALE` price atoms. Without a residual the price is
/// known only to the atom and `price_atoms` is taken as it.
pub fn exact_atoms(price_atoms: i64, residual: Option<SubAtoms>) -> Result<i128> {
    let whole = i128::from(price_atoms)
        .checked_mul(10_i128.pow(u32::from(MARK_EXACT_SCALE)))
        .ok_or("mark price overflow")?;
    let Some(residual) = residual else {
        return Ok(whole);
    };
    let shift = MARK_EXACT_SCALE.checked_sub(residual.scale).ok_or("mark residual scale exceeds the exact scale")?;
    i128::from(residual.numerator)
        .checked_mul(10_i128.pow(u32::from(shift)))
        .and_then(|fraction| whole.checked_add(fraction))
        .ok_or_else(|| "mark price overflow".into())
}

/// A venue mark or index price. `price_atoms` is the integer price that
/// ledger accounting, account health and risk budgets read; `residual`
/// keeps the venue's own precision for valuation. Both come from
/// `from_venue`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialMark {
    /// The venue price rounded to the nearest instrument price atom, a half
    /// atom rounding up.
    pub price_atoms: i64,
    pub receive_ns: u64,
    /// Venue precision below the atom: the exact venue price is
    /// `price_atoms + residual`. Absent in marks taken from account evidence
    /// and in the index price: no finer precision is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual: Option<SubAtoms>,
}
impl OfficialMark {
    /// The one derivation of the integer price from the venue decimal
    /// `venue_atoms / 10^venue_scale`: the nearest atom at `price_decimals`
    /// (a half atom rounds up), with the remainder kept as the residual.
    pub fn from_venue(venue_atoms: i128, venue_scale: u8, price_decimals: u8, receive_ns: u64) -> Result<Self> {
        if venue_atoms <= 0 {
            return Err("non-positive venue price".into());
        }
        if venue_scale > MARK_EXACT_SCALE || price_decimals > MARK_EXACT_SCALE {
            return Err("venue price exceeds the exact mark scale".into());
        }
        let (price_atoms, residual) = match venue_scale.checked_sub(price_decimals) {
            None | Some(0) => {
                let price = venue_atoms
                    .checked_mul(10_i128.pow(u32::from(price_decimals - venue_scale)))
                    .ok_or("venue price overflow")?;
                (price, SubAtoms { numerator: 0, scale: 0 })
            }
            Some(mut scale) => {
                let unit = 10_i128.pow(u32::from(scale));
                let price = venue_atoms.checked_add(unit / 2).ok_or("venue price overflow")? / unit;
                let mut numerator = venue_atoms - price * unit;
                while scale > 0 && numerator % 10 == 0 {
                    numerator /= 10;
                    scale -= 1;
                }
                let numerator = i64::try_from(numerator).map_err(|_| "venue price residual overflow")?;
                (price, SubAtoms { numerator, scale })
            }
        };
        let mark = Self {
            price_atoms: i64::try_from(price_atoms).map_err(|_| "venue price overflow")?,
            receive_ns,
            residual: Some(residual),
        };
        if !mark.valid() {
            return Err("invalid venue price".into());
        }
        Ok(mark)
    }
    /// A positive price whose residual lies in [−½, ½) atom.
    pub fn valid(&self) -> bool {
        self.price_atoms > 0
            && self.residual.is_none_or(|residual| {
                if residual.scale > MARK_EXACT_SCALE {
                    return false;
                }
                let unit = 10_i128.pow(u32::from(residual.scale));
                let twice = 2 * i128::from(residual.numerator);
                -unit <= twice && twice < unit
            })
    }
    /// The exact venue price in 10^-`MARK_EXACT_SCALE` price atoms.
    pub fn exact_atoms(&self) -> Result<i128> {
        exact_atoms(self.price_atoms, self.residual)
    }
    /// The exact venue price in ticks of `tick` atoms, as a numerator over
    /// a positive denominator.
    pub fn exact_ticks(&self, tick: i64) -> Result<(i128, i128)> {
        if tick <= 0 {
            return Err("invalid tick".into());
        }
        let denominator = i128::from(tick)
            .checked_mul(10_i128.pow(u32::from(MARK_EXACT_SCALE)))
            .ok_or("mark tick overflow")?;
        Ok((self.exact_atoms()?, denominator))
    }
    /// The exact price rounded down to a tick: the market-support coordinate.
    pub fn floor_ticks(&self, tick: i64) -> Result<i64> {
        let (numerator, denominator) = self.exact_ticks(tick)?;
        i64::try_from(numerator.div_euclid(denominator)).map_err(|_| "mark tick overflow".into())
    }
    /// The exact price rounded up to a price atom: the integer price margin
    /// is bounded at. Margin never decreases in price, so this never
    /// understates the margin at the venue's own mark.
    pub fn margin_atoms(&self) -> Result<i64> {
        let up = self.residual.is_some_and(|residual| residual.numerator > 0);
        self.price_atoms.checked_add(i64::from(up)).ok_or_else(|| "mark price overflow".into())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTrade {
    pub trade_id: u64,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    /// Exchange-reported aggregate quantity excluding RPI executions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_quantity: Option<i64>,
    pub receive_ns: u64,
    /// The venue's individual trade ids the aggregate covers (Binance
    /// aggTrade `f`, `l`). Endpoints identify executions; an interior ID
    /// alone is not positive evidence of membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_ids: Option<(u64, u64)>,
}
impl PublicTrade {
    pub(crate) fn valid_amount(&self) -> bool {
        self.price > 0
            && self.quantity > 0
            && self.normal_quantity.is_none_or(|quantity| (0..=self.quantity).contains(&quantity))
    }

    pub(crate) fn native_range(&self) -> Result<(u64, u64)> {
        self.trade_ids
            .filter(|(first, last)| {
                first <= last
                    && self.valid_amount()
                    && matches!(self.side, -1 | 1)
            })
            .ok_or_else(|| "invalid canonical aggregate trade payload".into())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticker {
    pub bid: i64,
    pub bid_quantity: i64,
    pub ask: i64,
    pub ask_quantity: i64,
    pub receive_ns: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Level {
    pub price: i64,
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub bid_floor: i64,
    pub ask_ceiling: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    pub coverage: Coverage,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    pub epoch: u64,
    pub parent_sequence: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}
/// Price -> quantity of one side of a book, ascending by price: the subset
/// of the `BTreeMap` API the kernel uses, over a persistent map. Serialized
/// exactly as a `BTreeMap<i64, i64>` (a JSON object in price order).
///
/// `digest` names the content without walking it: the sum, modulo 2^256 by
/// 64-bit limbs without carry, of SHA-256(price, quantity) over the levels.
/// It is maintained on every change and is a function of the content alone
/// (two sides with the same levels have the same digest, whatever their
/// history); it is derived, never serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Levels {
    map: imbl::OrdMap<i64, i64>,
    digest: [u64; 4],
}
impl Serialize for Levels {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.map.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for Levels {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(imbl::OrdMap::<i64, i64>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}
fn level_digest(price: i64, quantity: i64) -> [u64; 4] {
    use sha2::{Digest, Sha256};
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&price.to_le_bytes());
    bytes[8..].copy_from_slice(&quantity.to_le_bytes());
    let hash = Sha256::digest(bytes);
    std::array::from_fn(|limb| {
        u64::from_le_bytes(
            hash[limb * 8..limb * 8 + 8]
                .try_into()
                .expect("eight bytes"),
        )
    })
}
impl Levels {
    pub fn new() -> Self {
        Self::default()
    }
    fn account(&mut self, price: i64, quantity: i64, present: bool) {
        let level = level_digest(price, quantity);
        for (sum, limb) in self.digest.iter_mut().zip(level) {
            *sum = if present {
                sum.wrapping_add(limb)
            } else {
                sum.wrapping_sub(limb)
            };
        }
    }
    /// Content identity of this side (see the type).
    pub fn digest(&self) -> String {
        self.digest
            .iter()
            .map(|limb| format!("{limb:016x}"))
            .collect()
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn get(&self, price: &i64) -> Option<&i64> {
        self.map.get(price)
    }
    pub fn insert(&mut self, price: i64, quantity: i64) -> Option<i64> {
        if self.get(&price) == Some(&quantity) {
            return Some(quantity);
        }
        let old = self.map.insert(price, quantity);
        if let Some(old) = old {
            self.account(price, old, false);
        }
        self.account(price, quantity, true);
        old
    }
    pub fn remove(&mut self, price: &i64) -> Option<i64> {
        let old = self.map.remove(price);
        if let Some(old) = old {
            self.account(*price, old, false);
        }
        old
    }
    pub fn clear(&mut self) {
        self.map.clear();
        self.digest = [0; 4];
    }
    pub fn first_key_value(&self) -> Option<(&i64, &i64)> {
        self.map.get_min().map(|(k, v)| (k, v))
    }
    pub fn last_key_value(&self) -> Option<(&i64, &i64)> {
        self.map.get_max().map(|(k, v)| (k, v))
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&i64, &i64)> {
        self.map.iter()
    }
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &i64> {
        self.map.keys()
    }
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &i64> {
        self.map.values()
    }
}
impl<'a> IntoIterator for &'a Levels {
    type Item = (&'a i64, &'a i64);
    type IntoIter = imbl::ordmap::Iter<'a, i64, i64, imbl::shared_ptr::DefaultSharedPtr>;
    fn into_iter(self) -> Self::IntoIter {
        self.map.iter()
    }
}
impl std::ops::Index<&i64> for Levels {
    type Output = i64;
    fn index(&self, price: &i64) -> &i64 {
        self.map.get(price).expect("no book level at this price")
    }
}
impl FromIterator<(i64, i64)> for Levels {
    fn from_iter<I: IntoIterator<Item = (i64, i64)>>(iter: I) -> Self {
        let mut levels = Self::default();
        for (price, quantity) in iter {
            levels.insert(price, quantity);
        }
        levels
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub units: Units,
    snapshot_side_levels: [usize; 2],
    pub epoch: u64,
    pub sequence: u64,
    pub receive_ns: u64,
    /// Persistent maps: a book (and the kernel state holding it) is copied
    /// in O(1) and shares structure with the copy, so rolling back a refused
    /// record never copies thousands of levels. Same order and serialized
    /// form as a `BTreeMap`.
    pub bids: Levels,
    pub asks: Levels,
    pub coverage: Option<Coverage>,
    pub invalid: Option<String>,
}
pub(crate) struct Sweep {
    pub filled: i64,
    pub gross_product_atoms: i128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SweepPrefix {
    maximum_quantity: i64,
    levels: Vec<SweepLevel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SweepLevel {
    price: i64,
    cumulative_quantity: i64,
    cumulative_product: i128,
}

impl SweepPrefix {
    /// Σ max(0, adverse price) × quantity over the levels the whole
    /// `maximum_quantity` sweeps, in price atoms × quantity atoms, against
    /// `reference`: below it for a sell (`side` −1, the bids), above it for
    /// a buy (+1, the asks). A level on the favourable side of `reference`
    /// credits nothing. Err when the covered depth does not absorb the
    /// whole quantity: what the rest would cost is not observed.
    pub(crate) fn adverse_product(&self, side: i8, reference: i64) -> Result<i128> {
        if reference <= 0 || ![-1, 1].contains(&side) {
            return Err("invalid sweep reference".into());
        }
        if self.levels.last().map_or(0, |level| level.cumulative_quantity) < self.maximum_quantity {
            return Err("Unknown: the covered book does not absorb the whole sweep".into());
        }
        let mut before = 0_i64;
        let mut total = 0_i128;
        for level in &self.levels {
            let take = level.cumulative_quantity - before;
            before = level.cumulative_quantity;
            let adverse = if side < 0 { reference - level.price } else { level.price - reference };
            if adverse > 0 {
                total = i128::from(adverse).checked_mul(i128::from(take))
                    .and_then(|cost| total.checked_add(cost)).ok_or("sweep slippage overflow")?;
            }
        }
        Ok(total)
    }

    pub(crate) fn quote(&self, quantity: i64) -> Result<Sweep> {
        if quantity <= 0 || quantity > self.maximum_quantity {
            return Err("sweep quantity outside the covered prefix".into());
        }
        let index = self.levels.partition_point(|level| level.cumulative_quantity < quantity);
        let prior = index.checked_sub(1).map(|index| &self.levels[index]);
        let prior_quantity = prior.map_or(0, |level| level.cumulative_quantity);
        let prior_product = prior.map_or(0, |level| level.cumulative_product);
        let Some(level) = self.levels.get(index) else {
            return Ok(Sweep {
                filled: prior_quantity,
                gross_product_atoms: prior_product,
            });
        };
        let last_product = i128::from(level.price) * i128::from(quantity - prior_quantity);
        Ok(Sweep {
            filled: quantity,
            gross_product_atoms: prior_product.checked_add(last_product).ok_or("sweep overflow")?,
        })
    }
}

impl Book {
    /// The depth and coverage consumed by the execution queue projection.
    pub(crate) fn shares_queue_depth(&self, other: &Self) -> bool {
        let limits = |book: &Self| {
            book.coverage.as_ref().map(|c| (c.bid_floor, c.ask_ceiling))
        };
        self.bids.map.ptr_eq(&other.bids.map)
            && self.asks.map.ptr_eq(&other.asks.map)
            && self.invalid.is_some() == other.invalid.is_some()
            && limits(self) == limits(other)
    }

    pub fn new(units: Units) -> Result<Self> {
        units.validate()?;
        Ok(Self {
            units,
            snapshot_side_levels: [0; 2],
            epoch: 0,
            sequence: 0,
            receive_ns: 0,
            bids: Levels::new(),
            asks: Levels::new(),
            coverage: None,
            invalid: Some("bootstrap_required".into()),
        })
    }
    fn apply_levels(&self, book: &mut Levels, levels: &[Level]) -> Result<()> {
        let mut seen = BTreeSet::new();
        for l in levels {
            if l.price <= 0
                || l.price % self.units.tick != 0
                || l.quantity < 0
                || l.quantity % self.units.lot != 0
                || !seen.insert(l.price)
            {
                return Err("invalid/duplicate canonical depth level".into());
            }
            if l.quantity == 0 {
                book.remove(&l.price);
            } else {
                book.insert(l.price, l.quantity);
            }
        }
        Ok(())
    }
    fn validate_state(&self) -> Result<()> {
        let bid = self.bids.last_key_value().ok_or("empty bid coverage")?.0;
        let ask = self.asks.first_key_value().ok_or("empty ask coverage")?.0;
        if bid >= ask {
            return Err("crossed canonical book".into());
        }
        let c = self
            .coverage
            .as_ref()
            .ok_or("missing continuous book coverage")?;
        if c.bid_floor <= 0
            || c.ask_ceiling <= c.bid_floor
            || *bid < c.bid_floor
            || *ask > c.ask_ceiling
        {
            return Err("best prices outside known coverage".into());
        }
        Ok(())
    }
    pub fn snapshot(&mut self, snapshot: &Snapshot) -> Result<()> {
        if snapshot.epoch <= self.epoch
            || snapshot.sequence == 0
            || snapshot.receive_ns < self.receive_ns
        {
            return Err("stale canonical snapshot".into());
        }
        let mut next = Self::new(self.units)?;
        next.epoch = snapshot.epoch;
        next.sequence = snapshot.sequence;
        next.receive_ns = snapshot.receive_ns;
        next.coverage = Some(snapshot.coverage.clone());
        next.invalid = None;
        let mut bids = Levels::new();
        let mut asks = Levels::new();
        next.apply_levels(&mut bids, &snapshot.bids)?;
        next.apply_levels(&mut asks, &snapshot.asks)?;
        next.snapshot_side_levels = [bids.len(), asks.len()];
        next.bids = bids;
        next.asks = asks;
        next.validate_state()?;
        *self = next;
        Ok(())
    }
    pub fn delta(&mut self, delta: &Delta) -> Result<()> {
        if self.invalid.is_some()
            || delta.epoch != self.epoch
            || delta.parent_sequence != self.sequence
            || delta.sequence <= self.sequence
            || delta.receive_ns < self.receive_ns
        {
            self.invalid = Some("canonical_depth_discontinuity".into());
            return Err("canonical depth continuity lost".into());
        }
        // Applied in place, with the previous quantity of every touched
        // level kept to undo a refused delta: a delta touches a few levels of
        // a book of thousands, which copying per record made the dominant
        // cost of a live stream. Outcome identical to applying it to a copy.
        let coverage = self.coverage.as_ref().ok_or("missing continuous book coverage")?;
        let (bid_floor, ask_ceiling) = (coverage.bid_floor, coverage.ask_ceiling);
        let mut undo = Vec::new();
        let update = (|| -> crate::Result<()> {
            Self::apply_levels_logged(&self.units, &mut self.bids, &delta.bids, &mut undo, 1, bid_floor)?;
            Self::apply_levels_logged(&self.units, &mut self.asks, &delta.asks, &mut undo, -1, ask_ceiling)?;
            self.validate_state()?;
            // Keep the best covered prefix at the depth established by the
            // snapshot. Its deepest retained level becomes the new boundary.
            while self.bids.len() > self.snapshot_side_levels[0] {
                let price = *self.bids.first_key_value().ok_or("empty bid coverage")?.0;
                undo.push((1, price, self.bids.remove(&price)));
            }
            while self.asks.len() > self.snapshot_side_levels[1] {
                let price = *self.asks.last_key_value().ok_or("empty ask coverage")?.0;
                undo.push((-1, price, self.asks.remove(&price)));
            }
            Ok(())
        })();
        if let Err(error) = update {
            self.undo(undo);
            self.invalid = Some(error.clone());
            return Err(error);
        }
        // Known depth only narrows: deltas that remove the deepest levels
        // tighten the floor/ceiling to what is still held, while a level a
        // delta adds beyond them does not make the unseen gap known. A
        // partial snapshot (Binance REST depth, at most 1000 levels) is
        // therefore never widened by later deltas.
        let old = self.coverage.as_ref().map(|c| (c.bid_floor, c.ask_ceiling));
        let bid_floor = self
            .bids
            .keys()
            .next()
            .copied()
            .map(|b| old.map_or(b, |(floor, _)| b.max(floor)));
        let ask_ceiling = self
            .asks
            .keys()
            .next_back()
            .copied()
            .map(|a| old.map_or(a, |(_, ceiling)| a.min(ceiling)));
        match (bid_floor, ask_ceiling) {
            (Some(bf), Some(ac)) if bf < ac => {
                self.sequence = delta.sequence;
                self.receive_ns = delta.receive_ns;
                self.coverage = Some(Coverage {
                    bid_floor: bf,
                    ask_ceiling: ac,
                });
            }
            _ => {
                self.undo(undo);
                return Err("delta leaves empty or crossed canonical book".into());
            }
        }
        Ok(())
    }
    /// `apply_levels` on one side, logging each level's previous quantity
    /// (side 1: bids, -1: asks) for `undo`.
    fn apply_levels_logged(
        units: &Units,
        book: &mut Levels,
        levels: &[Level],
        undo: &mut Vec<(i8, i64, Option<i64>)>,
        side: i8,
        boundary: i64,
    ) -> Result<()> {
        let mut seen = BTreeSet::new();
        for l in levels {
            if l.price <= 0
                || l.price % units.tick != 0
                || l.quantity < 0
                || l.quantity % units.lot != 0
                || !seen.insert(l.price)
            {
                return Err("invalid/duplicate canonical depth level".into());
            }
            if (side > 0 && l.price < boundary) || (side < 0 && l.price > boundary) {
                continue;
            }
            let previous = if l.quantity == 0 {
                book.remove(&l.price)
            } else {
                book.insert(l.price, l.quantity)
            };
            undo.push((side, l.price, previous));
        }
        Ok(())
    }
    /// Restore the levels `undo` logged, newest first.
    fn undo(&mut self, undo: Vec<(i8, i64, Option<i64>)>) {
        for (side, price, previous) in undo.into_iter().rev() {
            let book = if side > 0 {
                &mut self.bids
            } else {
                &mut self.asks
            };
            match previous {
                Some(quantity) => book.insert(price, quantity),
                None => book.remove(&price),
            };
        }
    }
    /// Frozen displayed depth after removing the maximum possibly visible
    /// own quantity at every old/new price. The result retains any unfilled
    /// quantity and only describes this book cut.
    pub(crate) fn sweep_prefix(
        &self, side: i8, quantity: i64, limit: Option<i64>, own: &BTreeMap<(i64, i64), i128>,
    ) -> Result<SweepPrefix> {
        if self.invalid.is_some() || ![-1, 1].contains(&side) || quantity <= 0
            || limit.is_some_and(|price| price <= 0)
        {
            return Err("invalid sweep request/book".into());
        }
        let c = self.coverage.as_ref().ok_or("missing sweep coverage")?;
        if side > 0 {
            let ceiling = limit.map_or(c.ask_ceiling, |price| price.min(c.ask_ceiling));
            Self::sweep_prefix_levels(side, quantity,
                self.asks.iter().take_while(|(price, _)| **price <= ceiling), own)
        } else {
            let floor = limit.map_or(c.bid_floor, |price| price.max(c.bid_floor));
            Self::sweep_prefix_levels(side, quantity,
                self.bids.iter().rev().take_while(|(price, _)| **price >= floor), own)
        }
    }

    fn sweep_prefix_levels<'a>(
        side: i8, quantity: i64, levels: impl Iterator<Item = (&'a i64, &'a i64)>,
        own: &BTreeMap<(i64, i64), i128>,
    ) -> Result<SweepPrefix> {
        let mut remaining = quantity;
        let mut notional = 0i128;
        let mut prefix = Vec::new();
        for (&price, &volume) in levels {
            let excluded = own.get(&(-i64::from(side), price)).copied().unwrap_or(0);
            if excluded < 0 || volume < 0 || price <= 0 {
                return Err("invalid displayed sweep quantity/price".into());
            }
            let external = i128::from(volume).saturating_sub(excluded).max(0);
            let take = i64::try_from(i128::from(remaining).min(external))
                .map_err(|_| "sweep quantity overflow")?;
            if take == 0 {
                continue;
            }
            notional = notional.checked_add(i128::from(price) * i128::from(take))
                .ok_or("sweep overflow")?;
            remaining -= take;
            prefix.push(SweepLevel {
                price,
                cumulative_quantity: quantity - remaining,
                cumulative_product: notional,
            });
            if remaining == 0 {
                break;
            }
        }
        Ok(SweepPrefix { maximum_quantity: quantity, levels: prefix })
    }
}
