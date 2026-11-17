//! One self-financing reward compiler for continuous and discrete controllers.
//! Markout is not an extra cost. Every fill/funding/cash leg is booked once on
//! its physical path; later private delivery changes information only.
use super::belief_qvi::Affine;
use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearWealth {
    pub tick_lot_value: f64,
    pub mark_axis: usize,
    /// Hidden inventories by discrete execution/resource mode and joint state.
    pub inventory: Vec<Vec<i64>>,
}
/// Liquidity role of a fill, which selects its rate in the contract's fee
/// schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Liquidity {
    Maker,
    Taker,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillLeg {
    /// Required when compiled into a program: the proportional fee rate is
    /// derived from (or checked against) the contract's fee schedule for this
    /// role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidity: Option<Liquidity>,
    /// With a bound price axis, price_ticks is an offset from that known price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_axis: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate: Option<f64>,
    pub side: i8,
    pub lots: i64,
    pub price_ticks: f64,
    /// Fixed money cost on top of the proportional fee; never negative (a
    /// rebate must come from the fee schedule).
    pub fee: f64,
}
impl LinearWealth {
    fn affine(&self, dimension: usize, intercept: f64, mark_coefficient: f64) -> Result<Affine> {
        if self.mark_axis >= dimension
            || !self.tick_lot_value.is_finite()
            || self.tick_lot_value <= 0.0
            || !intercept.is_finite()
            || !mark_coefficient.is_finite()
        {
            return Err("invalid linear wealth dimensions".into());
        }
        let mut coefficients = vec![0.0; dimension];
        coefficients[self.mark_axis] = mark_coefficient;
        Ok(Affine {
            intercept,
            coefficients,
            nonlinear: Vec::new(),
        })
    }
    /// ΔW = q Δm + Σσ f (m'−p) − fee + settled cash.
    pub fn transition(
        &self,
        dimension: usize,
        source: (usize, usize),
        destination: (usize, usize),
        mark_shift: f64,
        fills: &[FillLeg],
        settled_cash: f64,
    ) -> Result<Affine> {
        let mut mark_after = self.affine(dimension, mark_shift, 1.0)?;
        mark_after.nonlinear.clear();
        self.transition_affine(
            dimension,
            source,
            destination,
            &mark_after,
            fills,
            settled_cash,
        )
    }
    /// Same self-financing identity for coordinate-dependent execution prices
    /// and official mark resets. Fill quantities are exact local path integers.
    pub fn transition_affine(
        &self,
        dimension: usize,
        source: (usize, usize),
        destination: (usize, usize),
        mark_after: &Affine,
        fills: &[FillLeg],
        settled_cash: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(source.0)
            .and_then(|r| r.get(source.1))
            .ok_or("missing source inventory law")?;
        let q_next = *self
            .inventory
            .get(destination.0)
            .and_then(|r| r.get(destination.1))
            .ok_or("missing destination inventory law")?;
        if mark_after.coefficients.len() != dimension
            || !mark_after.nonlinear.is_empty()
            || !settled_cash.is_finite()
        {
            return Err("invalid affine wealth reset".into());
        }
        let mut reward = self.affine(
            dimension,
            q_next as f64 * mark_after.intercept * self.tick_lot_value + settled_cash,
            0.0,
        )?;
        for (value, after) in reward.coefficients.iter_mut().zip(&mark_after.coefficients) {
            *value = q_next as f64 * after * self.tick_lot_value;
        }
        reward.coefficients[self.mark_axis] -= q as f64 * self.tick_lot_value;
        let mut inventory = q;
        for fill in fills {
            if ![-1, 1].contains(&fill.side)
                || fill.lots <= 0
                || !fill.price_ticks.is_finite()
                || fill.price_axis.is_none() && fill.price_ticks <= 0.0
                || !fill.fee.is_finite()
                || fill.fee_rate.is_some_and(|v| !v.is_finite())
                || fill.price_axis.is_some_and(|a| a >= dimension)
            {
                return Err("invalid self-financing fill leg".into());
            }
            let signed = i64::from(fill.side)
                .checked_mul(fill.lots)
                .ok_or("inventory overflow")?;
            inventory = inventory.checked_add(signed).ok_or("inventory overflow")?;
            let price_cost = (signed as f64 + fill.fee_rate.unwrap_or(0.0) * fill.lots as f64)
                * self.tick_lot_value;
            reward.intercept -= price_cost * fill.price_ticks + fill.fee;
            if let Some(axis) = fill.price_axis {
                reward.coefficients[axis] -= price_cost;
            }
        }
        if inventory != q_next {
            return Err("wealth path and hidden inventory transition disagree".into());
        }
        if !reward.intercept.is_finite() || reward.coefficients.iter().any(|v| !v.is_finite()) {
            return Err("wealth compiler overflow".into());
        }
        Ok(reward)
    }
    pub fn funding(
        &self,
        dimension: usize,
        mode: usize,
        hidden: usize,
        settled_rate: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(mode)
            .and_then(|r| r.get(hidden))
            .ok_or("funding inventory law missing")?;
        if !settled_rate.is_finite() {
            return Err("invalid settled funding".into());
        }
        self.affine(
            dimension,
            0.0,
            -q as f64 * settled_rate * self.tick_lot_value,
        )
    }
    /// At session end W_mark has already been accumulated. Only executable
    /// liquidation relative to mark remains as the terminal continuation value.
    pub fn exit_continuation(
        &self,
        dimension: usize,
        mode: usize,
        hidden: usize,
        exit_ticks: f64,
        total_exit_cost: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(mode)
            .and_then(|r| r.get(hidden))
            .ok_or("exit inventory law missing")?;
        if !exit_ticks.is_finite()
            || exit_ticks <= 0.0
            || !total_exit_cost.is_finite()
            || total_exit_cost < 0.0
        {
            return Err("invalid executable terminal exit".into());
        }
        self.affine(
            dimension,
            q as f64 * exit_ticks * self.tick_lot_value - total_exit_cost,
            -q as f64 * self.tick_lot_value,
        )
    }
}

/// Analytic enclosure produced only by inspecting a joint flow's coefficients.
/// This type has no public fields or Deserialize implementation: a supplied
/// pair of safe endpoints is not a whole-path proof.
#[derive(Debug, Clone)]
pub struct DeterministicPathEnclosure {
    initial: crate::risk::PathRiskState,
    end_seconds: f64,
    endpoint_wealth: crate::risk::PathInterval,
    whole_path_wealth: crate::risk::PathInterval,
    whole_path_margin: Option<crate::risk::PathInterval>,
}
impl DeterministicPathEnclosure {
    pub(crate) fn matches(&self, state: &crate::risk::PathRiskState) -> bool {
        &self.initial == state
    }
    pub(crate) fn end_seconds(&self) -> f64 {
        self.end_seconds
    }
    pub(crate) fn endpoint_wealth(&self) -> crate::risk::PathInterval {
        self.endpoint_wealth
    }
    pub(crate) fn whole_path_wealth(&self) -> crate::risk::PathInterval {
        self.whole_path_wealth
    }
    pub(crate) fn whole_path_margin(&self) -> Option<crate::risk::PathInterval> {
        self.whole_path_margin
    }
}
/// All inputs refer to one actual conditional-theta branch and the same flow
/// used by K, before a segment with no physical jump. `physical_axis_start`
/// excludes only the posterior simplex coordinates, which are held fixed on
/// this conditional physical branch. A physical jump must split the segment.
pub struct DeterministicPathInput<'a> {
    pub flow: &'a super::belief_qvi::FlowSpec,
    pub coordinates: &'a [f64],
    pub physical_axis_start: usize,
    pub hidden: usize,
    pub inventory_lots: i64,
    pub lot_atoms: i64,
    pub mark_wealth: Option<&'a super::belief_qvi::JointMarkWealth>,
    pub initial: &'a crate::risk::PathRiskState,
    pub end_seconds: f64,
}
/// Prove a whole continuous segment under the supplied joint model. Constant
/// physical drift and identically zero diffusion imply x(s)=x(0)+b*s. The
/// running cash rate must be affine and independent of moving coordinates,
/// so both cash and marked wealth are affine in time. The hull of their
/// analytically derived endpoints therefore encloses the entire path.
///
/// Returns None for a nonconstant drift, nonzero diffusion, nonlinear cash
/// law, or cash depending on a moving coordinate. Checking variance only at
/// the starting point would not prove zero diffusion and is never used here.
/// Statistical adequacy and the splitter's approximation error remain
/// separate obligations. Margin can be propagated without an account margin
/// law only when every physical coordinate and cash are proved stationary.
pub fn enclose_deterministic_path(
    input: DeterministicPathInput<'_>,
) -> Result<Option<DeterministicPathEnclosure>> {
    use crate::risk::{PathInterval, add_interval, integer_interval, mul_interval, sub_interval};
    let DeterministicPathInput {
        flow,
        coordinates,
        physical_axis_start,
        hidden,
        inventory_lots,
        lot_atoms,
        mark_wealth,
        initial,
        end_seconds,
    } = input;
    let dimension = coordinates.len();
    if physical_axis_start > dimension
        || flow.drift.len() != dimension
        || flow.variance.len() != dimension
        || coordinates.iter().any(|v| !v.is_finite())
        || !end_seconds.is_finite()
        || end_seconds < initial.at_seconds
        || lot_atoms <= 0
        || inventory_lots.checked_mul(lot_atoms) != Some(initial.quantity_atoms)
    {
        return Err("deterministic path input does not match physical branch".into());
    }
    initial.wealth.validate()?;
    if let Some(margin) = initial.margin_buffer {
        margin.validate()?;
    }
    fn valid(field: &Affine, dimension: usize) -> Result<()> {
        if field.coefficients.len() != dimension
            || !field.intercept.is_finite()
            || field.coefficients.iter().any(|v| !v.is_finite())
        {
            return Err("invalid deterministic path coefficient".into());
        }
        Ok(())
    }
    fn constant(field: &Affine) -> bool {
        field.nonlinear.is_empty() && field.coefficients.iter().all(|v| *v == 0.0)
    }
    for field in flow.variance.iter().chain(&flow.drift) {
        valid(field, dimension)?;
    }
    if flow
        .variance
        .iter()
        .any(|field| !constant(field) || field.intercept != 0.0)
    {
        return Ok(None);
    }
    for factor in &flow.factors {
        valid(&factor.variance, dimension)?;
        if factor.loadings.len() != dimension || factor.loadings.iter().any(|v| !v.is_finite()) {
            return Err("invalid deterministic path diffusion factor".into());
        }
        if factor.loadings.iter().any(|v| *v != 0.0)
            && (!constant(&factor.variance) || factor.variance.intercept != 0.0)
        {
            return Ok(None);
        }
    }
    if flow.drift[physical_axis_start..]
        .iter()
        .any(|field| !constant(field))
    {
        return Ok(None);
    }
    let cash = flow
        .wealth_rate
        .get(hidden)
        .ok_or("missing deterministic cash rate")?;
    valid(cash, dimension)?;
    if !cash.nonlinear.is_empty()
        || cash.coefficients.iter().enumerate().any(|(axis, value)| {
            axis >= physical_axis_start && *value != 0.0 && flow.drift[axis].intercept != 0.0
        })
    {
        return Ok(None);
    }
    let mut cash_rate = PathInterval::point(cash.intercept);
    for (coefficient, coordinate) in cash.coefficients.iter().zip(coordinates) {
        cash_rate = add_interval(
            cash_rate,
            mul_interval(
                PathInterval::point(*coefficient),
                PathInterval::point(*coordinate),
            )?,
        )?;
    }
    let mut wealth_rate = cash_rate;
    if let Some(mark) = mark_wealth {
        if mark.mark_axis < physical_axis_start
            || mark.mark_axis >= dimension
            || !mark.tick_lot_value.is_finite()
            || mark.tick_lot_value <= 0.0
        {
            return Err("invalid deterministic mark wealth map".into());
        }
        let mark_rate = mul_interval(
            integer_interval(i128::from(inventory_lots)),
            mul_interval(
                PathInterval::point(mark.tick_lot_value),
                PathInterval::point(flow.drift[mark.mark_axis].intercept),
            )?,
        )?;
        wealth_rate = add_interval(wealth_rate, mark_rate)?;
    } else if inventory_lots != 0 {
        // A nonzero physical inventory without its mark mapping omits wealth.
        return Ok(None);
    }
    let duration = sub_interval(
        PathInterval::point(end_seconds),
        PathInterval::point(initial.at_seconds),
    )?;
    let endpoint_wealth = add_interval(initial.wealth, mul_interval(wealth_rate, duration)?)?;
    let whole_path_wealth = PathInterval {
        lower: initial.wealth.lower.min(endpoint_wealth.lower),
        upper: initial.wealth.upper.max(endpoint_wealth.upper),
    };
    let stationary = flow.drift[physical_axis_start..]
        .iter()
        .all(|field| field.intercept == 0.0)
        && cash_rate == PathInterval::point(0.0);
    Ok(Some(DeterministicPathEnclosure {
        initial: initial.clone(),
        end_seconds,
        endpoint_wealth,
        whole_path_wealth,
        whole_path_margin: if stationary {
            initial.margin_buffer
        } else {
            None
        },
    }))
}
