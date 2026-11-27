//! Outward enclosures of the actual joint-law expression tree on physical boxes.
//!
//! These are field/reset bounds, not transition, first-hit, posterior-transport,
//! or value certificates. Every expression variant uses its physical law;
//! uncertain conditional denominators remain explicit Unknown results.
use super::{Affine, Nonlinear, Reset};
use crate::{Result, joint::qvi::cell_enclosure::Interval};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownField {
    ConditionalDenominator,
    ExponentialRange,
    UnboundedCoordinate,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FieldEnclosure {
    Known(Interval),
    Unknown(UnknownField),
}

/// Domain for an unresolved physical destination. Only the source theta is
/// fixed: no mesh end, Gaussian mean or last observed price bounds the path.
pub(super) struct GlobalPhysicalDomain {
    coordinates: Vec<Interval>,
    unbounded: Vec<usize>,
    theta_prefix: usize,
    selected: Option<usize>,
}

impl GlobalPhysicalDomain {
    pub(super) fn new(model: &super::Model) -> Self {
        let theta_prefix = model.hidden_states - 1;
        Self {
            coordinates: vec![Interval::point(0.0); model.dimension],
            unbounded: (theta_prefix..model.dimension).collect(),
            theta_prefix,
            selected: None,
        }
    }

    pub(super) fn select(&mut self, theta: usize) {
        if let Some(i) = self.selected.take() {
            self.coordinates[i] = Interval::point(0.0);
        }
        self.selected = (theta < self.theta_prefix).then_some(theta);
        if let Some(i) = self.selected {
            self.coordinates[i] = Interval::point(1.0);
        }
    }

    pub(super) fn range(&self, field: &Affine) -> Option<Interval> {
        match field
            .enclose_with_unbounded_axes(&self.coordinates, &self.unbounded)
            .ok()?
        {
            FieldEnclosure::Known(v) => Some(v),
            FieldEnclosure::Unknown(_) => None,
        }
    }

    pub(super) fn rate_cap(&self, field: &Affine) -> Option<Interval> {
        let v = self.range(field)?;
        (v.lower >= 0.0).then_some(Interval::point(v.upper))
    }
}

/// exp(x) for a nonnegative binary endpoint up to 700. Range reduction is
/// interval arithmetic; the positive Taylor tail is bounded by its next term
/// times a geometric majorant. No libm accuracy assumption enters the bound.
fn positive_exp(x: f64) -> Result<Interval> {
    if !(0.0..=700.0).contains(&x) {
        return Err("exponential enclosure endpoint outside internal range".into());
    }
    let mut reduced = Interval::point(x);
    let mut squares = 0;
    while reduced.upper > 0.125 {
        reduced = reduced.mul(Interval::point(0.5))?;
        squares += 1;
    }
    let mut sum = Interval::point(1.0);
    let mut term = Interval::point(1.0);
    for n in 1..=24 {
        term = term
            .mul(reduced)?
            .div_positive(Interval::point(f64::from(n)))?;
        sum = sum.add(term)?;
    }
    let next = term.mul(reduced)?.div_positive(Interval::point(25.0))?;
    let ratio = reduced.div_positive(Interval::point(26.0))?;
    let tail = next.div_positive(Interval::point(1.0).sub(ratio)?)?;
    sum = sum.add(Interval {
        lower: 0.0,
        upper: tail.upper,
    })?;
    for _ in 0..squares {
        sum = sum.mul(sum)?;
    }
    Ok(sum)
}

pub(in crate::joint) fn exp_endpoint(x: f64) -> Result<Interval> {
    if x >= 0.0 {
        positive_exp(x)
    } else if x < -700.0 {
        // Monotonicity gives an enclosure without underflow or calling exp.
        let upper = Interval::point(1.0)
            .div_positive(positive_exp(700.0)?)?
            .upper;
        Ok(Interval { lower: 0.0, upper })
    } else {
        Interval::point(1.0).div_positive(positive_exp(-x)?)
    }
}

fn exponential(value: Interval) -> Result<FieldEnclosure> {
    if value.upper > 700.0 {
        return Ok(FieldEnclosure::Unknown(UnknownField::ExponentialRange));
    }
    Ok(FieldEnclosure::Known(Interval {
        lower: exp_endpoint(value.lower)?.lower.max(0.0),
        upper: exp_endpoint(value.upper)?.upper,
    }))
}

fn sigmoid_endpoint(x: f64) -> Result<Interval> {
    // exp(-abs(x)) never overflows, including for the full finite input range.
    let e = exp_endpoint(-x.abs())?;
    let denominator = Interval::point(1.0).add(e)?;
    if x >= 0.0 {
        Interval::point(1.0).div_positive(denominator)
    } else {
        e.div_positive(denominator)
    }
}

// Integer counts must not silently round to a point above 2^53.
fn integer(value: i64) -> Result<Interval> {
    if value < 0 {
        return Err("negative mark count".into());
    }
    let rounded = value as f64;
    Ok(if value <= 9_007_199_254_740_992 {
        Interval::point(rounded)
    } else {
        Interval {
            lower: rounded.next_down(),
            upper: rounded.next_up(),
        }
    })
}

fn probability(value: Interval) -> Interval {
    Interval {
        lower: value.lower.max(0.0),
        upper: value.upper.min(1.0),
    }
}

// Return q^n and 1-q^n without subtracting nearly equal numbers. The CDF
// recurrence F(a+b)=F(a)+q^a F(b) preserves tiny positive success masses.
fn geometric(success: f64, mut count: u64) -> Result<(Interval, Interval)> {
    let mut power = probability(Interval::point(1.0).sub(Interval::point(success))?);
    let mut cdf = Interval::point(success);
    let mut result_power = Interval::point(1.0);
    let mut result_cdf = Interval::point(0.0);
    while count != 0 {
        if count & 1 != 0 {
            result_cdf = probability(result_cdf.add(result_power.mul(cdf)?)?);
            result_power = probability(result_power.mul(power)?);
        }
        count >>= 1;
        if count != 0 {
            cdf = probability(cdf.add(power.mul(cdf)?)?);
            power = probability(power.mul(power)?);
        }
    }
    Ok((result_power, result_cdf))
}

impl super::super::hawkes::MarkLaw {
    /// Enclose bin mass plus the open geometric tail, without a tail cutoff.
    pub(in crate::joint) fn quantity_mass_enclosure(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<Interval> {
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid mark quantity interval".into());
        }
        let mut mass = Interval::point(0.0);
        for bin in self
            .bins
            .iter()
            .filter(|b| b.offset == offset && b.probability > 0.0)
        {
            let lo = lower.max(bin.lower);
            let hi = upper.unwrap_or(bin.upper).min(bin.upper);
            if hi >= lo {
                mass = mass.add(
                    Interval::point(bin.probability)
                        .mul(integer(hi - lo + 1)?)?
                        .div_positive(integer(bin.upper - bin.lower + 1)?)?,
                )?;
            }
        }
        let lo = lower.max(self.tail_start);
        if self.tail_offset == offset
            && self.tail_probability > 0.0
            && upper.is_none_or(|hi| hi >= lo)
        {
            let width = match upper {
                Some(hi) => geometric(self.tail_success, (hi - lo + 1) as u64)?.1,
                None => Interval::point(1.0),
            };
            mass = mass.add(
                Interval::point(self.tail_probability)
                    .mul(geometric(self.tail_success, (lo - self.tail_start) as u64)?.0)?
                    .mul(width)?,
            )?;
        }
        mass.lower = mass.lower.max(0.0);
        mass.validate()?;
        Ok(mass)
    }
}

fn mark_probability(
    law: &super::super::hawkes::MarkLaw,
    kind: super::super::hawkes::EventKind,
    bounds: Option<&std::collections::BTreeMap<i64, i64>>,
    mark: Option<&super::super::hawkes::Mark>,
) -> Result<FieldEnclosure> {
    use super::super::hawkes::EventKind;
    law.validate()?;
    match (bounds, kind) {
        (None, EventKind::RemoveBid | EventKind::RemoveAsk) => {
            return Err("cancellation needs physical support".into());
        }
        (
            Some(_),
            EventKind::RemoveBid | EventKind::RemoveAsk | EventKind::AddBid | EventKind::AddAsk,
        )
        | (None, _) => {}
        (Some(_), _) => return Err("unexpected bounded mark channel".into()),
    }
    let mut denominator = Interval::point(1.0);
    if let Some(bounds) = bounds {
        if bounds.values().any(|n| *n < 0) {
            return Err("negative mark support".into());
        }
        denominator = Interval::point(0.0);
        for bin in &law.bins {
            let hi = bin.upper.min(bounds.get(&bin.offset).copied().unwrap_or(0));
            if hi >= bin.lower {
                denominator = denominator.add(
                    Interval::point(bin.probability)
                        .mul(integer(hi - bin.lower + 1)?)?
                        .div_positive(integer(bin.upper - bin.lower + 1)?)?,
                )?;
            }
        }
        let maximum = bounds.get(&law.tail_offset).copied().unwrap_or(0);
        if maximum >= law.tail_start {
            denominator = denominator
                .add(Interval::point(law.tail_probability).mul(
                    geometric(law.tail_success, (maximum - law.tail_start + 1) as u64)?.1,
                )?)?;
        }
    }
    if denominator.upper == 0.0 {
        return Ok(FieldEnclosure::Known(Interval::point(0.0)));
    }
    if denominator.lower <= 0.0 {
        return Ok(FieldEnclosure::Unknown(
            UnknownField::ConditionalDenominator,
        ));
    }
    let Some(mark) = mark else {
        return Ok(FieldEnclosure::Known(Interval::point(1.0)));
    };
    if mark.quantity <= 0
        || bounds.is_some_and(|b| mark.quantity > b.get(&mark.offset).copied().unwrap_or(0))
    {
        return Ok(FieldEnclosure::Known(Interval::point(0.0)));
    }
    let numerator = law.quantity_mass_enclosure(mark.offset, mark.quantity, Some(mark.quantity))?;
    // Do not clip this value to one: MarkLaw::validate currently accepts a
    // normalization tolerance, so an unbounded stored binary mass can exceed
    // one slightly. Enclose the stored law faithfully; certification of exact
    // stochastic mass belongs to the transition operator.
    Ok(FieldEnclosure::Known(numerator.div_positive(denominator)?))
}

impl Affine {
    /// Sufficient, recursively checked regularity on an open neighbourhood of
    /// this box. This proves local ODE uniqueness for the smooth expression
    /// grammar; a finite interval value alone would not prove regularity.
    pub(crate) fn locally_lipschitz_on(&self, coordinates: &[Interval]) -> Result<bool> {
        if self.coefficients.len() != coordinates.len() {
            return Err("regularity coordinate dimension mismatch".into());
        }
        for term in &self.nonlinear {
            let regular = match term {
                Nonlinear::Product { left, right } => {
                    left.locally_lipschitz_on(coordinates)?
                        && right.locally_lipschitz_on(coordinates)?
                }
                Nonlinear::Quotient {
                    numerator,
                    denominator,
                } => {
                    numerator.locally_lipschitz_on(coordinates)?
                        && denominator.locally_lipschitz_on(coordinates)?
                        && matches!(denominator.enclose(coordinates)?, FieldEnclosure::Known(value) if value.lower > 0.0)
                }
                Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                    field.locally_lipschitz_on(coordinates)?
                }
                Nonlinear::HawkesMark { .. } => false,
            };
            if !regular {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Affine {
    /// Uniform enclosure on a Cartesian physical cell. All operands are exact
    /// stored binary coefficients; this includes every nested nonlinear term.
    /// Unknown is contagious and must not be converted to a point or zero.
    pub fn enclose(&self, coordinates: &[Interval]) -> Result<FieldEnclosure> {
        self.enclose_with_unbounded_axes(coordinates, &[])
    }

    /// The placeholder coordinates on these axes have no finite support. A
    /// capped Hawkes baseline may read them through globally defined affine
    /// features. Its sigmoid remains in [0,1] on *every* diffusion path.
    pub(crate) fn enclose_with_unbounded_axes(
        &self,
        coordinates: &[Interval],
        axes: &[usize],
    ) -> Result<FieldEnclosure> {
        use super::gaussian::depends;
        let depends_on_unbounded = !axes.is_empty() && depends(self, axes);
        if axes.iter().any(|&a| self.coefficients.get(a) != Some(&0.0)) {
            return Ok(FieldEnclosure::Unknown(UnknownField::UnboundedCoordinate));
        }
        if self.coefficients.len() != coordinates.len() {
            return Err("affine enclosure dimension mismatch".into());
        }
        let mut value = Interval::point(self.intercept);
        value.validate()?;
        for (coefficient, coordinate) in self.coefficients.iter().zip(coordinates) {
            value = value.add(Interval::point(*coefficient).mul(*coordinate)?)?;
        }
        for term in &self.nonlinear {
            let enclosed = match term {
                Nonlinear::Product { left, right } => {
                    // Queue-lift multiplies a marked intensity by a kernel
                    // probability. Both fields see the same physical tube;
                    // neither may read a Gaussian coordinate as its mean.
                    match (
                        left.enclose_with_unbounded_axes(coordinates, axes)?,
                        right.enclose_with_unbounded_axes(coordinates, axes)?,
                    ) {
                        (FieldEnclosure::Known(left), FieldEnclosure::Known(right)) => {
                            let mut product = left.mul(right)?;
                            if left.lower >= 0.0 && right.lower >= 0.0 {
                                product.lower = product.lower.max(0.0);
                            }
                            FieldEnclosure::Known(product)
                        }
                        (FieldEnclosure::Unknown(reason), _)
                        | (_, FieldEnclosure::Unknown(reason)) => FieldEnclosure::Unknown(reason),
                    }
                }
                Nonlinear::Quotient {
                    numerator,
                    denominator,
                } => {
                    match (
                        numerator.enclose_with_unbounded_axes(coordinates, axes)?,
                        denominator.enclose_with_unbounded_axes(coordinates, axes)?,
                    ) {
                        (FieldEnclosure::Known(n), FieldEnclosure::Known(d)) => {
                            if d.lower > 0.0 {
                                FieldEnclosure::Known(n.div_positive(d)?)
                            } else if n == Interval::point(0.0) && d == Interval::point(0.0) {
                                // Exactly the same zero-mass convention as Affine::at.
                                FieldEnclosure::Known(Interval::point(0.0))
                            } else {
                                FieldEnclosure::Unknown(UnknownField::ConditionalDenominator)
                            }
                        }
                        (FieldEnclosure::Unknown(reason), _)
                        | (_, FieldEnclosure::Unknown(reason)) => FieldEnclosure::Unknown(reason),
                    }
                }
                Nonlinear::Exponential { weight, field } => {
                    match field.enclose_with_unbounded_axes(coordinates, axes)? {
                        FieldEnclosure::Known(field) => match exponential(field)? {
                            FieldEnclosure::Known(exp) => {
                                FieldEnclosure::Known(Interval::point(*weight).mul(exp)?)
                            }
                            unknown => unknown,
                        },
                        unknown => unknown,
                    }
                }
                Nonlinear::Logistic { weight, field }
                    if field.nonlinear.is_empty() && depends(field, axes) =>
                {
                    // The argument is a globally defined affine function. No
                    // finite box (or evaluation at the posterior mean) is needed.
                    if field.coefficients.len() != coordinates.len()
                        || !field.intercept.is_finite()
                        || !weight.is_finite()
                        || field.coefficients.iter().any(|x| !x.is_finite())
                    {
                        return Err("invalid global sigmoid field".into());
                    }
                    let w = *weight;
                    FieldEnclosure::Known(Interval {
                        lower: w.min(0.0),
                        upper: w.max(0.0),
                    })
                }
                Nonlinear::Logistic { weight, field } => {
                    match field.enclose_with_unbounded_axes(coordinates, axes)? {
                        FieldEnclosure::Known(field) => {
                            let sigmoid = Interval {
                                lower: sigmoid_endpoint(field.lower)?.lower.max(0.0),
                                upper: sigmoid_endpoint(field.upper)?.upper.min(1.0),
                            };
                            FieldEnclosure::Known(Interval::point(*weight).mul(sigmoid)?)
                        }
                        unknown => unknown,
                    }
                }
                Nonlinear::HawkesMark {
                    weight,
                    parameters,
                    features,
                    memory_axes,
                    channel,
                    mark,
                    context,
                    ..
                } => {
                    let c = parameters
                        .channels
                        .get(*channel)
                        .ok_or("unknown Hawkes channel")?;
                    if memory_axes.len() != parameters.channels.len()
                        || memory_axes.iter().any(|r| r.len() != parameters.beta.len())
                        || features.len() != c.weights.len()
                        || context.bounds.len() != parameters.channels.len()
                    {
                        return Err("Hawkes enclosure schema".into());
                    }
                    if !c.cap.is_finite() || c.cap <= 0.0 {
                        return Err("invalid Hawkes cap".into());
                    }
                    if memory_axes.iter().flatten().any(|m| axes.contains(m)) {
                        return Ok(FieldEnclosure::Unknown(UnknownField::UnboundedCoordinate));
                    }
                    let mut unbounded_eta = false;
                    let mut eta = Interval::point(0.0);
                    for (feature, coefficient) in features.iter().zip(&c.weights) {
                        if depends_on_unbounded && depends(feature, axes) {
                            if !feature.nonlinear.is_empty() {
                                return Ok(FieldEnclosure::Unknown(
                                    UnknownField::UnboundedCoordinate,
                                ));
                            }
                            unbounded_eta |= *coefficient != 0.0;
                        } else {
                            match feature.enclose(coordinates)? {
                                FieldEnclosure::Known(value) => {
                                    eta = eta.add(value.mul(Interval::point(*coefficient))?)?
                                }
                                unknown => return Ok(unknown),
                            }
                        }
                    }
                    let mut rate = if unbounded_eta {
                        Interval {
                            lower: 0.0,
                            upper: c.cap,
                        }
                    } else {
                        Interval {
                            lower: sigmoid_endpoint(eta.lower)?.lower.max(0.0),
                            upper: sigmoid_endpoint(eta.upper)?.upper.min(1.0),
                        }
                        .mul(Interval::point(c.cap))?
                    };
                    let row = parameters
                        .excitation
                        .get(*channel)
                        .ok_or("Hawkes excitation row absent")?;
                    if row.len() != memory_axes.len() {
                        return Err("Hawkes excitation dimensions".into());
                    }
                    for (couplings, axes) in row.iter().zip(memory_axes) {
                        if couplings.len() != axes.len() {
                            return Err("Hawkes excitation dimensions".into());
                        }
                        for (coupling, axis) in couplings.iter().zip(axes) {
                            let memory =
                                *coordinates.get(*axis).ok_or("Hawkes memory axis missing")?;
                            memory.validate()?;
                            if !coupling.is_finite() || *coupling < 0.0 || memory.lower < 0.0 {
                                return Err("invalid Hawkes excitation or memory cell".into());
                            }
                            rate = rate.add(memory.mul(Interval::point(*coupling))?)?;
                        }
                    }
                    match mark_probability(
                        &c.marks,
                        c.kind,
                        context.bounds[*channel].as_ref(),
                        mark.as_ref(),
                    )? {
                        FieldEnclosure::Known(probability) => {
                            let mut x = Interval::point(*weight).mul(rate)?.mul(probability)?;
                            if *weight >= 0.0 {
                                x.lower = x.lower.max(0.0);
                            }
                            FieldEnclosure::Known(x)
                        }
                        unknown => unknown,
                    }
                }
            };
            match enclosed {
                FieldEnclosure::Known(term) => {
                    let positive = value.lower >= 0.0 && term.lower >= 0.0;
                    value = value.add(term)?;
                    if positive {
                        value.lower = value.lower.max(0.0);
                    }
                }
                unknown => return Ok(unknown),
            }
        }
        Ok(FieldEnclosure::Known(value))
    }
}

#[derive(Debug, Clone)]
pub struct ResetEnclosure {
    pub mode: usize,
    pub coordinates: Vec<Interval>,
}
impl Reset {
    /// Enclose the full reset image, including all cross-axis couplings.
    pub fn enclose(&self, coordinates: &[Interval]) -> Result<ResetEnclosure> {
        let dimension = coordinates.len();
        if self.scale.len() != dimension
            || self.shift.len() != dimension
            || (!self.couplings.is_empty()
                && (self.couplings.len() != dimension
                    || self.couplings.iter().any(|row| row.len() != dimension)))
        {
            return Err("reset enclosure dimension mismatch".into());
        }
        let mut image = Vec::with_capacity(dimension);
        for (i, coordinate) in coordinates.iter().enumerate() {
            let mut value = coordinate
                .mul(Interval::point(self.scale[i]))?
                .add(Interval::point(self.shift[i]))?;
            if let Some(row) = self.couplings.get(i) {
                for (coefficient, coordinate) in row.iter().zip(coordinates) {
                    value = value.add(Interval::point(*coefficient).mul(*coordinate)?)?;
                }
            }
            image.push(value);
        }
        Ok(ResetEnclosure {
            mode: self.mode,
            coordinates: image,
        })
    }
}
