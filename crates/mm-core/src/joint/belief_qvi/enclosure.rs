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

// For 1 <= x <= 2, log(x)=2 sum z^(2j+1)/(2j+1), z=(x-1)/(x+1).
// The remaining positive series is bounded by a geometric majorant; this
// also gives log(2) without assuming libm logarithm error bounds.
fn log_reduced(x: Interval) -> Result<Interval> {
    let z = x
        .sub(Interval::point(1.0))?
        .div_positive(x.add(Interval::point(1.0))?)?;
    let z = Interval {
        lower: z.lower.max(0.0),
        upper: z.upper,
    };
    let square = z.mul(z)?;
    let mut power = z;
    let mut sum = Interval::point(0.0);
    for j in 0..48 {
        sum = sum.add(power.div_positive(Interval::point(f64::from(2 * j + 1)))?)?;
        power = power.mul(square)?;
    }
    let tail = power
        .div_positive(Interval::point(97.0))?
        .div_positive(Interval::point(1.0).sub(square)?)?;
    sum.add(Interval {
        lower: 0.0,
        upper: tail.upper,
    })?
    .mul(Interval::point(2.0))
}

fn log_endpoint(x: f64) -> Result<Interval> {
    if !x.is_finite() || x <= 0.0 {
        return Err("nonpositive logarithm enclosure".into());
    }
    let mut reduced = x;
    let mut exponent: i32 = 0;
    // Binary scaling is exact here, including lifting subnormals upward.
    while reduced < 1.0 {
        reduced *= 2.0;
        exponent -= 1;
    }
    while reduced > 2.0 {
        reduced *= 0.5;
        exponent += 1;
    }
    log_reduced(Interval::point(reduced))?
        .add(log_reduced(Interval::point(2.0))?.mul(Interval::point(f64::from(exponent)))?)
}

fn logarithm(x: Interval) -> Result<Interval> {
    x.validate()?;
    Ok(Interval {
        lower: log_endpoint(x.lower)?.lower,
        upper: log_endpoint(x.upper)?.upper,
    })
}

fn log_choose(n: i64, k: i64, budget: usize) -> Result<Interval> {
    let k = k.min(n - k);
    if k < 0 || k as u128 > budget as u128 {
        return Err("combinatorial enclosure budget exceeded".into());
    }
    let mut sum = Interval::point(0.0);
    for i in 1..=k {
        sum = sum.add(logarithm(integer(n - k + i)?)?.sub(logarithm(integer(i)?)?)?)?;
    }
    Ok(sum)
}

fn queue_probability(
    queue: &super::super::queue_lift::QueueProbability,
    coordinates: &[Interval],
) -> Result<FieldEnclosure> {
    use super::super::{hawkes::EventKind, market::Owner, queue_lift::topology_key};
    queue.budget.validate()?;
    queue.source.validate()?;
    if queue.mark.quantity <= 0
        || !queue.cancellation.age_coefficient.is_finite()
        || !queue.cancellation.rank_coefficient.is_finite()
    {
        return Err("invalid queue enclosure law".into());
    }
    let mut mapped = std::collections::BTreeMap::new();
    for mapping in &queue.age_axes {
        let age = *coordinates
            .get(mapping.axis)
            .ok_or("queue age coordinate missing")?;
        age.validate()?;
        if age.lower < 0.0 {
            return Err("negative queue age cell".into());
        }
        let book = match mapping.side {
            1 => &queue.source.bids,
            -1 => &queue.source.asks,
            _ => return Err("invalid queue-age side".into()),
        };
        let segment = book
            .get(&mapping.price)
            .and_then(|l| l.segments.get(mapping.segment))
            .ok_or("queue age topology changed")?;
        if !matches!(segment.owner, Owner::External { .. }) {
            return Err("age axis cannot overwrite own priority".into());
        }
        // Match the source law's sequential override if an axis occurs twice.
        mapped.insert((mapping.side, mapping.price, mapping.segment), age);
    }
    if !matches!(queue.kind, EventKind::RemoveBid | EventKind::RemoveAsk) {
        let branches = queue.source.event_branches(
            queue.kind,
            &queue.mark,
            &queue.cancellation,
            &queue.budget,
        )?;
        if branches.len() != 1 {
            return Err("noncancellation queue law is not deterministic".into());
        }
        return Ok(FieldEnclosure::Known(Interval::point(
            if topology_key(&branches[0].0)? == queue.destination_key {
                1.0
            } else {
                0.0
            },
        )));
    }
    let side = if queue.kind == EventKind::RemoveBid {
        1
    } else {
        -1
    };
    let (bid, ask) = queue.source.best()?;
    let price = (if side == 1 { bid } else { ask })
        .checked_add(queue.mark.offset)
        .ok_or("queue price overflow")?;
    let book = if side == 1 {
        &queue.source.bids
    } else {
        &queue.source.asks
    };
    let level = book
        .get(&price)
        .ok_or("cancellation targets absent liquidity")?;
    let count = queue.mark.quantity;
    if count > level.external()? {
        return Err("cancellation exceeds external liquidity".into());
    }
    let n = level.segments.len();
    let mut suffix = vec![0_i64; n + 1];
    for i in (0..n).rev() {
        suffix[i] = suffix[i + 1]
            .checked_add(
                if matches!(level.segments[i].owner, Owner::External { .. }) {
                    level.segments[i].quantity
                } else {
                    0
                },
            )
            .ok_or("queue sum overflow")?;
    }
    let total = integer(level.external()?)?;
    let mut rank = 0_i64;
    let mut states = vec![(Vec::<i64>::new(), count, Interval::point(0.0))];
    for (i, segment) in level.segments.iter().enumerate() {
        let (maximum, odds) = match segment.owner {
            Owner::Own(_) => (0, Interval::point(0.0)),
            Owner::External { born } => {
                let age = mapped
                    .get(&(side, price, i))
                    .copied()
                    .unwrap_or(Interval::point(queue.source.time).sub(Interval::point(born))?);
                (
                    segment.quantity,
                    age.mul(Interval::point(queue.cancellation.age_coefficient))?
                        .add(
                            integer(rank)?
                                .div_positive(total)?
                                .mul(Interval::point(queue.cancellation.rank_coefficient))?,
                        )?,
                )
            }
        };
        let mut next = Vec::new();
        for (prefix, left, score) in states {
            let lower = (left - suffix[i + 1]).max(0);
            let upper = left.min(maximum);
            for take in lower..=upper {
                if next.len() == queue.budget.states {
                    return Err("exact cancellation enclosure exceeds state budget".into());
                }
                let mut allocation = prefix.clone();
                allocation.push(take);
                next.push((
                    allocation,
                    left - take,
                    score
                        .add(log_choose(maximum, take, queue.budget.events)?)?
                        .add(integer(take)?.mul(odds)?)?,
                ));
            }
        }
        states = next;
        rank = rank
            .checked_add(maximum)
            .ok_or("queue rank overflow")?;
    }
    if states.is_empty() {
        return Err("empty feasible queue allocation support".into());
    }
    let shift = states
        .iter()
        .map(|(_, _, s)| s.upper)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut numerator = Interval::point(0.0);
    let mut denominator = Interval::point(0.0);
    for (allocation, left, score) in states {
        if left != 0 {
            return Err("incomplete cancellation allocation".into());
        }
        let shifted = score.sub(Interval::point(shift))?;
        let weight = match exponential(Interval {
            lower: shifted.lower,
            upper: shifted.upper.min(0.0),
        })? {
            FieldEnclosure::Known(weight) => weight,
            unknown => return Ok(unknown),
        };
        denominator = denominator.add(weight)?;
        let mut state = queue.source.clone();
        state.cancel_external(side, price, count)?;
        let target = if side == 1 {
            &mut state.bids
        } else {
            &mut state.asks
        };
        let level = target.get_mut(&price).ok_or("missing cancellation level")?;
        for (segment, take) in level.segments.iter_mut().zip(allocation) {
            segment.quantity -= take;
        }
        level.segments.retain(|s| s.quantity > 0);
        target.retain(|_, level| !level.segments.is_empty());
        state.best()?;
        if topology_key(&state)? == queue.destination_key {
            numerator = numerator.add(weight)?;
        }
    }
    if denominator.lower <= 0.0 {
        return Ok(FieldEnclosure::Unknown(
            UnknownField::ConditionalDenominator,
        ));
    }
    Ok(FieldEnclosure::Known(probability(
        numerator.div_positive(denominator)?,
    )))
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
                // Piecewise hazards and discrete queue support require a
                // stratum-aware regularity proof, not a finite value box.
                Nonlinear::Queue { .. }
                | Nonlinear::Hazard { .. }
                | Nonlinear::HawkesMark { .. } => false,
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
                Nonlinear::Queue { probability }
                    if probability.age_axes.iter().any(|a| axes.contains(&a.axis)) =>
                {
                    FieldEnclosure::Unknown(UnknownField::UnboundedCoordinate)
                }
                Nonlinear::Queue { probability } => queue_probability(probability, coordinates)?,
                Nonlinear::Hazard {
                    hazard,
                    age_axis,
                    features,
                    ..
                } => {
                    if !axes.is_empty()
                        && (axes.contains(age_axis) || features.iter().any(|f| depends(f, axes)))
                    {
                        return Ok(FieldEnclosure::Unknown(UnknownField::UnboundedCoordinate));
                    }
                    hazard.validate()?;
                    let age = *coordinates
                        .get(*age_axis)
                        .ok_or("hazard age coordinate missing")?;
                    age.validate()?;
                    if age.lower < 0.0 {
                        return Err("negative hazard age cell".into());
                    }
                    let mut eta = Interval::point(0.0);
                    if features.len() != hazard.coefficients.len() {
                        return Err("hazard feature schema".into());
                    }
                    for (feature, coefficient) in features.iter().zip(&hazard.coefficients) {
                        match feature.enclose(coordinates)? {
                            FieldEnclosure::Known(value) => {
                                eta = eta.add(value.mul(Interval::point(*coefficient))?)?
                            }
                            unknown => return Ok(unknown),
                        }
                    }
                    let first = hazard
                        .knots
                        .partition_point(|t| *t <= age.lower)
                        .saturating_sub(1);
                    let last = hazard
                        .knots
                        .partition_point(|t| *t <= age.upper)
                        .saturating_sub(1);
                    let logs = &hazard.log_rates[first..=last];
                    exponential(eta.add(Interval {
                        lower: logs.iter().copied().fold(f64::INFINITY, f64::min),
                        upper: logs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    })?)?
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
