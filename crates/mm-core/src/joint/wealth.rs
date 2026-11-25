//! One self-financing reward compiler for continuous and discrete controllers.
//! Markout is not an extra cost. Every fill/funding/cash leg is booked once on
//! its physical path; later private delivery changes information only.
use super::belief_qvi::Affine;
use crate::Result;
use serde::{Deserialize, Serialize};
/// Risk preference and reference equity fixed for the lifetime of one authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapitalUtility {
    pub eta: f64,
    pub reference_equity_product_atoms: i128,
}

impl CapitalUtility {
    /// Conditional expected utility on the represented physical paths. The
    /// account anchor and every subsequent cash/mark increment use product atoms.
    pub(super) fn expected(
        &self, account: crate::risk::PathInterval,
        posterior: &super::belief_qvi::JointPosterior, money_decimals: u8,
    ) -> Result<super::qvi::cell_enclosure::Interval> {
        self.expected_with_inventory(account, posterior, money_decimals, |_| Ok(0.0))
    }

    pub(super) fn expected_with_inventory(
        &self, account: crate::risk::PathInterval,
        posterior: &super::belief_qvi::JointPosterior, money_decimals: u8,
        adjustment_atoms: impl Fn(&super::belief_qvi::JointBranch) -> Result<f64>,
    ) -> Result<super::qvi::cell_enclosure::Interval> {
        use super::qvi::cell_enclosure::Interval;
        let scale = crate::risk::integer_interval(10_i128.checked_pow(u32::from(money_decimals))
            .ok_or("utility money scale overflow")?);
        let mut value = Interval::point(0.0);
        let mut mass = Interval::point(0.0);
        for branch in posterior.branches.iter() {
            if branch.wealth_is_mean || !branch.mass.is_finite() || branch.mass <= 0.0 {
                return Err("utility outside support: unresolved conditional wealth distribution".into());
            }
            let accrued = branch.accrued_wealth_bounds;
            let equity = account.add(accrued.mul(scale)?)?
                .add(Interval::point(adjustment_atoms(branch)?))?;
            let payoff = self.terminal_bounds(equity)?;
            let weight = Interval::point(branch.mass);
            value = value.add(weight.mul(Interval { lower: payoff.lower, upper: payoff.upper })?)?;
            mass = mass.add(weight)?;
        }
        if mass.upper < 1.0 - 1e-10 || mass.lower > 1.0 + 1e-10 {
            return Err("incomplete represented utility measure".into());
        }
        value.div_positive(mass)
    }
    pub fn validate(&self) -> Result<()> {
        if self.reference_equity_product_atoms <= 0 || !self.eta.is_finite() || self.eta <= 0.0 {
            return Err("utility needs positive reference equity and risk aversion".into());
        }
        Ok(())
    }

    /// Outward utility bounds for one path with net equity expressed in
    /// reference-equity atoms. Apply before averaging over joint outcomes.
    pub fn terminal_bounds(
        &self, equity_atoms: crate::risk::PathInterval,
    ) -> Result<crate::risk::PathInterval> {
        use super::belief_qvi::enclosure::exp_endpoint;
        use crate::risk::{PathInterval as I, integer_interval};
        self.validate()?;
        let reference = integer_interval(self.reference_equity_product_atoms);
        let gain = equity_atoms.sub(reference)?.div_positive(reference)?;
        let exponent = gain.mul(I::point(-self.eta))?;
        let exponential = I {
            lower: exp_endpoint(exponent.lower)?.lower,
            upper: exp_endpoint(exponent.upper)?.upper,
        };
        I::point(1.0).sub(exponential)?.div_positive(I::point(self.eta))
    }

    /// Convert exact settlement cash to utility without dropping fee residuals.
    pub fn settled_bounds(&self, cash: i128, denominator: i128) -> Result<crate::risk::PathInterval> {
        use crate::risk::integer_interval;
        let equity = integer_interval(cash).div_positive(integer_interval(denominator))?;
        self.terminal_bounds(equity)
    }

    /// Terminal path payoff; callers integrate these values over joint outcomes.
    pub fn terminal(&self, net_equity_product_atoms: i128) -> Result<f64> {
        self.validate()?;
        let reference = self.reference_equity_product_atoms;
        let change = net_equity_product_atoms.abs_diff(reference) as f64 / reference as f64;
        let relative_gain = if net_equity_product_atoms < reference { -change } else { change };
        let exponent = -self.eta * relative_gain;
        let value = if exponent == 0.0 {
            relative_gain
        } else {
            -exponent.exp_m1() / self.eta
        };
        value.is_finite().then_some(value).ok_or_else(|| "terminal utility outside numeric range".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinearWealth {
    pub tick_lot_value: f64,
    pub mark_axis: usize,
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
    /// Compile a physical path from the inventory of its two execution states.
    pub(crate) fn transition_at_inventory(
        &self,
        dimension: usize,
        (q, q_next): (i64, i64),
        mark_after: &Affine,
        fills: &[FillLeg],
        settled_cash: &Affine,
    ) -> Result<Affine> {
        if mark_after.coefficients.len() != dimension
            || !mark_after.nonlinear.is_empty()
            || settled_cash.coefficients.len() != dimension
            || !settled_cash.nonlinear.is_empty()
            || !settled_cash.intercept.is_finite()
            || settled_cash.coefficients.iter().any(|v| !v.is_finite())
        {
            return Err("invalid affine wealth reset".into());
        }
        let mut reward = self.affine(
            dimension,
            q_next as f64 * mark_after.intercept * self.tick_lot_value + settled_cash.intercept,
            0.0,
        )?;
        for (value, after) in reward.coefficients.iter_mut().zip(&mark_after.coefficients) {
            *value = q_next as f64 * after * self.tick_lot_value;
        }
        for (value, cash) in reward.coefficients.iter_mut().zip(&settled_cash.coefficients) {
            *value += cash;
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
    endpoint_margin: Option<crate::risk::PathInterval>,
    endpoint_coordinates: Vec<crate::risk::PathInterval>,
    numerical_endpoint: Vec<f64>,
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
    pub(crate) fn endpoint_margin(&self) -> Option<crate::risk::PathInterval> {
        self.endpoint_margin
    }
    pub(crate) fn endpoint_coordinates(&self) -> &[crate::risk::PathInterval] {
        &self.endpoint_coordinates
    }
    pub(crate) fn numerical_endpoint(&self) -> &[f64] {
        &self.numerical_endpoint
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
    /// The path contract; its isolated margin law (if any) maps the same
    /// mark tube to the exchange margin buffer.
    pub contract: Option<&'a crate::risk::PathRiskContract>,
}
/// Enclose a deterministic locally Lipschitz segment of the actual joint flow.
/// A Picard inclusion establishes a physical state tube over the entire time
/// interval. Endpoint coordinate uncertainty is carried into the next segment;
/// an uncertified jump/reset invalidates that tube instead of restarting it
/// from a numerical point. Nonzero diffusion and unproved regularity remain Unknown.
/// The cash law is enclosed on that same tube and the mark increment is booked
/// with the same physical inventory as K. An exchange margin functional is a
/// separate obligation: an initial margin observation alone cannot certify
/// its evolution over a positive duration, even for stationary modeled flows.
pub fn enclose_deterministic_path(
    input: DeterministicPathInput<'_>,
) -> Result<Option<DeterministicPathEnclosure>> {
    use super::belief_qvi::enclosure::FieldEnclosure;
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
        contract,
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
    if !initial.has_physical_coordinate_support() {
        return Ok(None);
    }
    let Some(initial_wealth) = initial.wealth else {
        return Ok(None);
    };
    initial_wealth.validate()?;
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
    if initial.physical_coordinate_tube.is_some()
        && initial
            .physical_coordinate_reference
            .as_ref()
            .is_none_or(|reference| {
                reference.len() != dimension
                    || reference[physical_axis_start..] != coordinates[physical_axis_start..]
            })
    {
        // Slot transport, command projection and other coordinate resets
        // require their own certified interval reset; never reuse an old tube
        // merely because its dimensions still fit the destination mode.
        return Ok(None);
    }
    let mut start = match &initial.physical_coordinate_tube {
        Some(tube) if tube.len() == dimension => tube.clone(),
        Some(_) => return Err("carried physical tube dimension differs from joint flow".into()),
        None => coordinates
            .iter()
            .copied()
            .map(PathInterval::point)
            .collect(),
    };
    // The diagnostic theta prefix is conditioned separately on this actual
    // latent-theta branch; it is never evolved as a physical coordinate.
    for axis in 0..physical_axis_start {
        start[axis] = PathInterval::point(coordinates[axis]);
    }
    for coordinate in &start {
        coordinate.validate()?;
    }
    let duration = sub_interval(
        PathInterval::point(end_seconds),
        PathInterval::point(initial.at_seconds),
    )?;
    let all_times = PathInterval {
        lower: 0.0,
        upper: duration.upper,
    };
    let mut tube = start.clone();
    let mut endpoint = start.clone();
    // Solve the homogeneous, uncoupled physical axes before enclosing the
    // coupled subsystem. In particular a stiff Hawkes decay need not satisfy
    // the Picard box condition beta * dt < 1. Both the start tube and the
    // elapsed time are intervals; the numerical reference is not the start.
    let mut coupled = Vec::new();
    for axis in physical_axis_start..dimension {
        let field = &flow.drift[axis];
        match field.own_axis_slope(axis) {
            Some(c) if c <= 0.0 && field.intercept == 0.0 => {
                if c != 0.0 && duration.upper > 0.0 {
                    use super::belief_qvi::enclosure::exp_endpoint;
                    let exponent = mul_interval(PathInterval::point(c), duration)?;
                    let lo = exp_endpoint(exponent.lower.min(0.0))?;
                    let hi = if exponent.upper == exponent.lower {
                        lo
                    } else {
                        exp_endpoint(exponent.upper.min(0.0))?
                    };
                    let factor = PathInterval {
                        lower: lo.lower.max(0.0),
                        upper: hi.upper.min(1.0),
                    };
                    endpoint[axis] = mul_interval(start[axis], factor)?;
                    tube[axis] = PathInterval {
                        lower: start[axis].lower.min(endpoint[axis].lower),
                        upper: start[axis].upper.max(endpoint[axis].upper),
                    };
                }
            }
            _ => coupled.push(axis),
        }
    }
    let mut enclosed = false;
    for _ in 0..64 {
        let mut image = start.clone();
        for &axis in &coupled {
            let FieldEnclosure::Known(rate) = flow.drift[axis].enclose(&tube)? else {
                return Ok(None);
            };
            image[axis] = add_interval(start[axis], mul_interval(all_times, rate)?)?;
            endpoint[axis] = add_interval(start[axis], mul_interval(duration, rate)?)?;
        }
        if coupled.iter().all(|&axis| {
            image[axis].lower >= tube[axis].lower && image[axis].upper <= tube[axis].upper
        }) {
            // A value enclosure does not establish uniqueness. Verify the
            // actual drift expression is locally Lipschitz throughout this
            // tube (including strictly positive conditional denominators).
            for &axis in &coupled {
                if !flow.drift[axis].locally_lipschitz_on(&tube)? {
                    return Ok(None);
                }
            }
            enclosed = true;
            break;
        }
        // Inflation only proposes a candidate. The subsequent interval
        // inclusion is the proof; neither iteration count nor point samples
        // provide a path certificate. Failure to contain returns Unknown.
        for &axis in &coupled {
            let lo = tube[axis].lower.min(image[axis].lower);
            let hi = tube[axis].upper.max(image[axis].upper);
            let padding = ((hi - lo) * 0.125)
                .max(lo.abs().max(hi.abs()) * 1e-14)
                .max(1e-14);
            let candidate = PathInterval {
                lower: (lo - padding).next_down(),
                upper: (hi + padding).next_up(),
            };
            if !candidate.lower.is_finite() || !candidate.upper.is_finite() {
                return Ok(None);
            }
            tube[axis] = candidate;
        }
    }
    if !enclosed {
        return Ok(None);
    }
    let cash = flow
        .wealth_rate
        .get(hidden)
        .ok_or("missing deterministic cash rate")?;
    valid(cash, dimension)?;
    let FieldEnclosure::Known(cash_rate) = cash.enclose(&tube)? else {
        return Ok(None);
    };
    let mut endpoint_delta = mul_interval(cash_rate, duration)?;
    let mut path_delta = mul_interval(cash_rate, all_times)?;
    if let Some(mark) = mark_wealth {
        if mark.mark_axis < physical_axis_start
            || mark.mark_axis >= dimension
            || !mark.tick_lot_value.is_finite()
            || mark.tick_lot_value <= 0.0
        {
            return Err("invalid deterministic mark wealth map".into());
        }
        let quantity_value = mul_interval(
            integer_interval(i128::from(inventory_lots)),
            PathInterval::point(mark.tick_lot_value),
        )?;
        endpoint_delta = add_interval(
            endpoint_delta,
            mul_interval(
                quantity_value,
                sub_interval(endpoint[mark.mark_axis], start[mark.mark_axis])?,
            )?,
        )?;
        path_delta = add_interval(
            path_delta,
            mul_interval(
                quantity_value,
                sub_interval(tube[mark.mark_axis], start[mark.mark_axis])?,
            )?,
        )?;
    } else if inventory_lots != 0 {
        return Ok(None);
    }
    let endpoint_wealth = add_interval(initial_wealth, endpoint_delta)?;
    let whole_path_wealth = add_interval(initial_wealth, path_delta)?;
    // Only the isolated position's mark PnL is identified on a no-jump
    // segment with no modeled cash flow. Trading cash rates (including a
    // credit) cannot be assigned to the isolated wallet by this witness.
    let (whole_path_margin, endpoint_margin) = match (
        contract.and_then(|c| c.isolated_margin.as_ref().map(|law| (c, law))),
        initial.margin_buffer,
        mark_wealth,
    ) {
        _ if end_seconds == initial.at_seconds => (initial.margin_buffer, initial.margin_buffer),
        (Some((contract, law)), Some(margin), Some(mark))
            if cash_rate == PathInterval::point(0.0) =>
        {
            // The consumer matches the initial state; bind the law used to
            // create the margin witness to that state's contract as well.
            if initial.contract_sha256 != contract.fingerprint()? {
                return Err("deterministic path contract does not match initial resources".into());
            }
            let buffer = |marks| {
                law.mark_only_margin(
                    contract,
                    initial.quantity_atoms,
                    margin,
                    start[mark.mark_axis],
                    marks,
                )
            };
            (
                Some(buffer(tube[mark.mark_axis])?),
                Some(buffer(endpoint[mark.mark_axis])?),
            )
        }
        _ => (None, None),
    };
    Ok(Some(DeterministicPathEnclosure {
        initial: initial.clone(),
        end_seconds,
        endpoint_wealth,
        whole_path_wealth,
        whole_path_margin,
        endpoint_margin,
        endpoint_coordinates: endpoint,
        numerical_endpoint: coordinates
            .iter()
            .enumerate()
            .map(|(axis, value)| {
                if axis < physical_axis_start {
                    Ok(*value)
                } else {
                    Ok(*value
                        + flow.drift[axis].flow_increment(
                            axis,
                            coordinates,
                            end_seconds - initial.at_seconds,
                        )?)
                }
            })
            .collect::<Result<Vec<_>>>()?,
    }))
}

/// Arithmetic on the represented path law. Forecast mesh, missing support and
/// statistical errors remain separate from these intervals.
#[derive(Debug, Clone, Serialize)]
pub struct ForecastStage {
    pub accrued_wealth: super::qvi::cell_enclosure::Interval,
    pub prefix_path_risk: Option<super::qvi::cell_enclosure::Interval>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForecastBoundaryRisk {
    pub boundary: crate::risk::PathRiskBoundary,
    pub probability: Option<super::qvi::cell_enclosure::Interval>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForecastEndpointValue {
    pub stage: ForecastStage,
    /// Incremental modeled policy value after the observation cut.
    pub incremental_estimate: f64,
    pub incremental_bound: Option<super::qvi::cell_enclosure::Interval>,
    /// Arithmetic on the selected observable graph, including its numerical leaves.
    /// Post-reset accrued wealth plus incremental_estimate, on the represented law.
    pub modeled_final_estimate: f64,
    /// Selected-policy leaf enclosure on the represented law. Unknown when a
    /// reachable leaf lacks a wealth bound; not a filtered-law certificate.
    pub modeled_final_wealth: Option<super::qvi::cell_enclosure::Interval>,
    /// Account wealth on first arrival at the absolute economic terminal T.
    pub modeled_wealth_at_terminal: Option<super::qvi::cell_enclosure::Interval>,
    /// Final disposed wealth less wealth at T, on the same selected policy.
    pub modeled_disposal_increment: Option<super::qvi::cell_enclosure::Interval>,
    pub modeled_path_risk: Option<super::qvi::cell_enclosure::Interval>,
    pub modeled_boundary_risk: Vec<ForecastBoundaryRisk>,
    pub unsupported_reasons: Vec<String>,
}

pub(super) fn represented_wealth<'a>(
    branches: impl Iterator<Item = &'a super::belief_qvi::JointBranch>,
) -> Result<super::qvi::cell_enclosure::Interval> {
    use super::qvi::cell_enclosure::Interval;
    let mut mass = Interval::point(0.0);
    let mut wealth = mass;
    for branch in branches {
        let p = Interval::point(branch.mass);
        let bounds = branch.accrued_wealth_bounds;
        if !branch.mass.is_finite()
            || branch.mass <= 0.0
            || !branch.accrued_wealth.is_finite()
            || !(bounds.lower..=bounds.upper).contains(&branch.accrued_wealth)
        {
            return Err("invalid represented wealth atom".into());
        }
        mass = mass.add(p)?;
        wealth = wealth.add(p.mul(bounds)?)?;
    }
    if mass.upper < 1.0 - 1e-10 || mass.lower > 1.0 + 1e-10 {
        return Err("incomplete represented wealth measure".into());
    }
    wealth.div_positive(mass)
}
