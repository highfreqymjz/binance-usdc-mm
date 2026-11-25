//! Branch-local physical resource accounting. Receipt conditioning only
//! transports this state; a delayed notification never books its fill twice.
use super::*;
use crate::risk::{PathInterval, PathRiskContract, PathRiskInitial, PathRiskState};

pub(super) fn initial(
    law: &JointLaw,
    value: Option<PathRiskInitial>,
) -> Result<Option<PathRiskState>> {
    match (&law.path_risk, value) {
        (None, None) => Ok(None),
        (Some(contract), Some(value)) => Ok(Some(PathRiskState::new(contract, value)?)),
        _ => Err("joint path risk contract and initial resources must both be supplied".into()),
    }
}

fn contract_state<'a>(
    law: &'a JointLaw,
    branch: &'a mut JointBranch,
) -> Result<Option<(&'a PathRiskContract, &'a mut PathRiskState)>> {
    match (&law.path_risk, &mut branch.path_risk) {
        (None, None) => Ok(None),
        (Some(contract), Some(state)) => Ok(Some((contract, state))),
        _ => Err("joint path risk contract and branch resources disagree".into()),
    }
}

pub(in crate::joint) fn quantity(law: &JointLaw, mode: usize) -> Result<i64> {
    law.catalog
        .get(mode)
        .ok_or("joint risk physical mode absent")?
        .inventory_lots
        .checked_mul(law.lot_atoms)
        .ok_or_else(|| "joint risk physical quantity overflow".into())
}

fn mandate_floor(contract: &PathRiskContract) -> Result<PathInterval> {
    let floor = contract
        .mandate
        .utility
        .reference_equity_product_atoms
        .checked_sub(contract.mandate.maximum_loss_product_atoms)
        .ok_or("mandate loss floor overflow")?
        .max(contract.mandate.protected_product_atoms);
    contract.money_interval(floor)
}

/// Certain/possible *prospective* breach of either monetary mandate floor
/// or isolated margin on this no-jump path. An endpoint suffices to prove a
/// breach, but only the entire tube can prove the absence of a breach.
impl JointKernel<'_> {
    /// Enclose the free (no physical jump) financial crossing probability.
    /// Probe points only propose price barriers. Safety is established on
    /// each entire interval from the initial mark, including bracket edges.
    pub(super) fn diffusive_financial_breach(
        &self,
        point: &JointBranch,
        flow: &FlowSpec,
        theta: usize,
        mut crossing: impl FnMut(f64, bool) -> Result<PathInterval>,
    ) -> Result<PathInterval> {
        let mark = self
            .mark_wealth
            .ok_or("diffusive account path lacks mark mapping")?;
        let contract = self
            .law
            .path_risk
            .as_ref()
            .ok_or("missing account mandate")?;
        let isolated = contract
            .isolated_margin
            .as_ref()
            .ok_or("missing isolated margin schedule")?;
        let state = point
            .path_risk
            .as_ref()
            .ok_or("missing financial resources")?;
        let wealth = state
            .wealth
            .filter(|_| !state.wealth_unknown)
            .ok_or("missing verified wealth anchor")?;
        let margin = state.margin_buffer.ok_or("missing margin anchor")?;
        let floor = mandate_floor(contract)?;
        if wealth.upper < floor.lower || margin.upper <= 0.0 {
            return Ok(PathInterval::point(1.0));
        }
        let x = point.state.coordinates[mark.mark_axis];
        if x <= 0.0
            || point
                .covariance
                .as_ref()
                .is_some_and(|c| c.variance(mark.mark_axis) != 0.0)
        {
            return Err("account diffusion needs a positive point starting mark".into());
        }
        let cash = &flow.wealth_rate[theta];
        if cash.intercept != 0.0
            || !cash.nonlinear.is_empty()
            || cash.coefficients.iter().any(|c| *c != 0.0)
        {
            return Err(
                "unidentified isolated-wallet cash flow on diffusive account segment".into(),
            );
        }
        let slope = crate::risk::integer_interval(i128::from(
            self.law.catalog[point.state.mode].inventory_lots,
        ))
        .mul(PathInterval::point(mark.tick_lot_value))?;
        let amounts = |prices: PathInterval| -> Result<(PathInterval, PathInterval)> {
            Ok((
                wealth.add(slope.mul(prices.sub(PathInterval::point(x))?)?)?,
                isolated.mark_only_margin(
                    contract,
                    state.quantity_atoms,
                    margin,
                    PathInterval::point(x),
                    prices,
                )?,
            ))
        };
        let mut safe = [None; 2];
        let mut definite = [None; 2];
        let mut domain = [None; 2];
        for side in 0..2 {
            // Increasing widths. Failure at a price/maintenance support edge
            // leaves the last proved band intact; never extrapolate the bracket.
            for k in (0..=16).rev() {
                let width = x * 2.0_f64.powi(-k);
                let y = if side == 0 { x - width } else { x + width };
                if y == x {
                    continue;
                }
                if !y.is_finite() || y <= 0.0 {
                    break;
                }
                let span = PathInterval {
                    lower: x.min(y),
                    upper: x.max(y),
                };
                let Ok((w, m)) = amounts(span) else {
                    break;
                };
                domain[side] = Some(y);
                if w.lower >= floor.upper && m.lower > 0.0 {
                    safe[side] = Some(y);
                }
                if definite[side].is_none() {
                    let (w, m) = amounts(PathInterval::point(y))?;
                    if w.upper < floor.lower || m.upper <= 0.0 {
                        definite[side] = Some(y);
                    }
                }
            }
        }
        if domain.iter().any(Option::is_none) {
            return Err("no two-sided verified price domain for account diffusion".into());
        }
        let mut upper = PathInterval::point(0.0);
        let mut lower = 0.0_f64;
        for side in 0..2 {
            upper = upper.add(match safe[side] {
                Some(y) => crossing(y, side == 1)?,
                None => PathInterval::point(1.0),
            })?;
            if let (Some(y), Some(other)) = (definite[side], domain[1 - side]) {
                // Reaching y without first exiting the opposite edge gives a
                // valid continuous path to failure. The difference bound needs
                // no independence and does not assume affine maintenance.
                lower = lower.max(
                    crossing(y, side == 1)?
                        .sub(crossing(other, side == 0)?)?
                        .lower,
                );
            }
        }
        let result = PathInterval {
            lower,
            upper: upper.upper.min(1.0),
        };
        result.validate()?;
        Ok(result)
    }
    pub(super) fn financial_breach_without_jump(
        &self,
        point: &JointBranch,
        flow: &FlowSpec,
        theta: usize,
        dt: f64,
    ) -> Result<(bool, bool)> {
        use crate::joint::wealth::{DeterministicPathInput, enclose_deterministic_path};
        let contract = self
            .law
            .path_risk
            .as_ref()
            .ok_or("missing financial mandate")?;
        let initial = point
            .path_risk
            .as_ref()
            .ok_or("missing financial resources")?;
        let initial_w = initial
            .wealth
            .filter(|_| !initial.wealth_unknown)
            .ok_or("unverified wealth anchor for first-hit")?;
        let initial_m = initial
            .margin_buffer
            .ok_or("missing margin anchor for first-hit")?;
        let floor = mandate_floor(contract)?;
        let certain = |w: PathInterval, m: PathInterval| w.upper < floor.lower || m.upper <= 0.0;
        let possible = |w: PathInterval, m: PathInterval| w.lower < floor.upper || m.lower <= 0.0;
        if certain(initial_w, initial_m) || dt == 0.0 {
            return Ok((
                certain(initial_w, initial_m),
                possible(initial_w, initial_m),
            ));
        }
        let end = match first_arrival::exact_sum(initial.at_seconds, dt) {
            Some(exact) => PathInterval::point(exact),
            None => PathInterval::point(initial.at_seconds).add(PathInterval::point(dt))?,
        };
        // Even a zero-noise flow can start with an uncertain Gaussian coordinate.
        if point.covariance.is_some() {
            return Err("account first-hit lacks point initial coordinates".into());
        }
        let witness = |end_seconds| {
            enclose_deterministic_path(DeterministicPathInput {
                flow,
                coordinates: &point.state.coordinates,
                physical_axis_start: self.model.hidden_states - 1,
                hidden: theta,
                inventory_lots: self.law.catalog[point.state.mode].inventory_lots,
                lot_atoms: self.law.lot_atoms,
                mark_wealth: self.mark_wealth,
                initial,
                end_seconds,
                contract: Some(contract),
            })?
            .ok_or_else(|| {
                "no whole-path financial enclosure for this diffusion, drift or anchor".to_string()
            })
        };
        // Exceeding a limit at an earlier endpoint proves a hit by the true
        // horizon. Only an entire tube through the later endpoint proves no hit.
        let outer = witness(end.upper)?;
        let inner;
        let early = if end.lower == end.upper {
            &outer
        } else {
            inner = witness(end.lower.max(initial.at_seconds))?;
            &inner
        };
        Ok((
            certain(
                early.endpoint_wealth(),
                early
                    .endpoint_margin()
                    .ok_or("unbounded endpoint isolated margin")?,
            ),
            possible(
                outer.whole_path_wealth(),
                outer
                    .whole_path_margin()
                    .ok_or("unbounded whole-path isolated margin")?,
            ),
        ))
    }
}

impl JointBranch {
    pub(super) fn advance_path(
        &mut self,
        law: &JointLaw,
        end: f64,
        wealth_delta: f64,
    ) -> Result<()> {
        self.advance_path_interval(law, end, PathInterval::point(wealth_delta))
    }
    pub(super) fn advance_path_interval(
        &mut self,
        law: &JointLaw,
        end: f64,
        wealth_delta: PathInterval,
    ) -> Result<()> {
        if let Some((contract, state)) = contract_state(law, self)? {
            let mut next = state.clone();
            if end > next.at_seconds || wealth_delta != PathInterval::point(0.0) {
                next.mark_wealth_unknown();
            }
            next.advance_segment(contract, end, wealth_delta)?;
            *state = next;
        }
        Ok(())
    }
    pub(super) fn physical_path_jump(&mut self, law: &JointLaw, wealth_delta: f64) -> Result<()> {
        let mode = self.state.mode;
        if let Some((contract, state)) = contract_state(law, self)? {
            // This is the reset path when no physical enclosure exists,
            // not proof of a receipt-only transition. Even at unchanged
            // quantity and zero numerical wealth delta, the reset could move
            // the mark or change margin. Drop both anchors and latch Unknown
            // in the same transactional resource update.
            let mut next = state.clone();
            next.mark_wealth_unknown();
            next.apply_physical_jump(
                contract,
                quantity(law, mode)?,
                PathInterval::point(wealth_delta),
                None,
            )?;
            *state = next;
        }
        Ok(())
    }
    /// Transport a proved pre-jump tube through the actual affine reset and
    /// enclose its actual wealth expression. Slot/command projections that
    /// differ from this reset require a separate map and remain Unknown.
    pub(super) fn physical_path_reset(
        &mut self,
        law: &JointLaw,
        source: &JointBranch,
        reset: &Reset,
        wealth: &Affine,
        numerical_wealth: f64,
        sweep_row: Option<(SweepQuantity, &Affine)>,
    ) -> Result<()> {
        use super::enclosure::FieldEnclosure;
        let Some(initial) = source.path_risk.as_ref() else {
            return self.physical_path_jump(law, numerical_wealth);
        };
        if initial.quantity_atoms != quantity(law, source.state.mode)? {
            return Err("physical reset source inventory disagrees with path resources".into());
        }
        let prefix = self.theta.probabilities()?.len() - 1;
        let dimension = source.state.coordinates.len();
        if prefix > dimension || self.state.coordinates.len() != dimension {
            return Err("physical reset tube dimension mismatch".into());
        }
        if !initial.has_physical_coordinate_support()
            || self.path_risk.as_ref() != Some(initial)
            || initial.physical_coordinate_tube.is_some()
                && initial
                    .physical_coordinate_reference
                    .as_ref()
                    .is_none_or(|reference| {
                        reference.len() != dimension
                            || reference[prefix..] != source.state.coordinates[prefix..]
                    })
        {
            return self.physical_path_jump(law, numerical_wealth);
        }
        let mut coordinates = initial.physical_coordinate_tube.clone().unwrap_or_else(|| {
            source
                .state
                .coordinates
                .iter()
                .copied()
                .map(PathInterval::point)
                .collect()
        });
        if coordinates.len() != dimension {
            return Err("physical reset tube dimension mismatch".into());
        }
        for axis in 0..prefix {
            coordinates[axis] = PathInterval::point(source.state.coordinates[axis]);
        }
        let FieldEnclosure::Known(wealth_delta) = wealth.enclose(&coordinates)? else {
            return self.physical_path_jump(law, numerical_wealth);
        };
        // The physical mark reads source theta i. Only after applying the
        // reset does the point operator install destination theta j.
        let point_destination = reset.apply(&source.state)?;
        if point_destination.mode != self.state.mode
            || point_destination.coordinates[prefix..] != self.state.coordinates[prefix..]
        {
            return self.physical_path_jump(law, numerical_wealth);
        }
        let mut image = reset.enclose(&coordinates)?;
        // The numerical reset uses a representative integer, not the latent
        // trade size. Replace that coordinate *from the pre-jump tube* with
        // the range of actual excitation on this same physical row.
        if let Some((sweep, row)) = sweep_row {
            let [
                Nonlinear::HawkesMark {
                    parameters,
                    channel,
                    memory_axes,
                    ..
                },
            ] = row.nonlinear.as_slice()
            else {
                return Err("missing sweep memory source for path transport".into());
            };
            let c = parameters
                .channels
                .get(*channel)
                .ok_or("missing path sweep channel")?;
            let axes = memory_axes.get(*channel).ok_or("missing path sweep axes")?;
            if sweep.channel != *channel || axes.len() != parameters.beta.len() {
                return Err("path reset differs from physical sweep basis".into());
            }
            for (&axis, &beta) in axes.iter().zip(&parameters.beta) {
                if axis < prefix || axis >= dimension {
                    return Err("invalid physical memory axis".into());
                }
                image.coordinates[axis] = coordinates[axis].add(c.excitation_interval(
                    sweep.lower,
                    sweep.upper,
                    beta,
                )?)?;
            }
        }
        for (axis, interval) in image.coordinates[..prefix].iter_mut().enumerate() {
            *interval = PathInterval::point(self.state.coordinates[axis]);
        }
        let quantity = quantity(law, self.state.mode)?;
        let reference = self.state.coordinates.clone();
        if let Some((contract, state)) = contract_state(law, self)? {
            state.apply_physical_jump(contract, quantity, wealth_delta, None)?;
            state.physical_coordinate_tube = Some(image.coordinates);
            state.physical_coordinate_reference = Some(reference);
            state.physical_coordinate_tube_unknown = false;
        }
        Ok(())
    }
    pub(super) fn validate_path(&self, law: &JointLaw, time: f64) -> Result<()> {
        match (&law.path_risk, &self.path_risk) {
            (None, None) => Ok(()),
            (Some(contract), Some(state)) => {
                state.validate(contract)?;
                if state.at_seconds != time
                    || state.quantity_atoms != quantity(law, self.state.mode)?
                {
                    return Err("joint path risk clock or physical inventory disagrees".into());
                }
                Ok(())
            }
            _ => Err("joint path risk contract and branch resources disagree".into()),
        }
    }
}
