use super::{Forecast, Interval};

// Intersect each coordinate with its own domain before combining them.
// A large second moment cannot buy any slack in a probability.
fn moment_band(x: f64, error: f64, maximum: f64) -> mm_core::Result<Interval> {
    if !x.is_finite() || !error.is_finite() || error < 0.0 {
        return Err("invalid forecast or resolution".into());
    }
    let radius = error + 64.0 * f64::EPSILON * (1.0 + x.abs());
    Interval::new(x - radius, x + radius)?.clamp(0.0, maximum)
}

fn fill_bands(f: &Forecast, lots: i64) -> mm_core::Result<[Interval; 4]> {
    if lots <= 0 { return Err("nonpositive order size".into()); }
    let q = Interval::from_integer(i128::from(lots));
    Ok([q, moment_band(f.probability, f.error, 1.0)?,
        moment_band(f.lots, f.error, q.upper)?,
        moment_band(f.lots_squared, f.error, q.mul(q)?.upper)?])
}

fn marginal_bounds([q, p, m, s]: [Interval; 4], lots: i64) -> mm_core::Result<bool> {
    // On positive fills, (F-1)(F-q) <= 0 and (F-k)(F-k-1) >= 0
    // for every integer k. Select one supporting line without scanning q.
    let k = if p.upper > 0.0 { (m.lower / p.upper).floor() as i64 } else { 1 };
    let k = i128::from(k.clamp(1, lots));
    let lower = m.mul(Interval::from_integer(2*k + 1))?
        .sub(p.mul(Interval::from_integer(k*(k+1)))?)?;
    let qp = q.mul(p)?;
    let upper = q.add(Interval::point(1.0))?.mul(m)?.sub(qp)?;
    Ok(p.lower <= m.upper && m.lower <= qp.upper
        && m.mul(m)?.lower <= p.mul(s)?.upper
        && s.lower <= upper.upper && lower.lower <= s.upper)
}

pub(super) fn validated_bands(moments: &Forecast, lots: i64) -> Option<[Interval; 4]> {
    if !moments.lot_mark_ticks.is_finite()
        || !moments.lot_mark_sensitivity.iter().chain(&moments.applied_tilt)
            .flatten().all(|value| value.is_finite()) {
        return None;
    }
    let bands = fill_bands(moments, lots).ok()?;
    marginal_bounds(bands, lots).ok()?.then_some(bands)
}

pub(super) fn joint_bounds(
    joint: &mm_core::control::select::JointFillForecast,
    [qa, pa, ma, sa]: [Interval; 4],
    [qb, pb, mb, sb]: [Interval; 4],
) -> mm_core::Result<bool> {
    let cap = qa.mul(qb)?;
    let p = moment_band(joint.probability, joint.error, 1.0)?;
    let cross = moment_band(joint.lots, joint.error, cap.upper)?;
    let first_cap = qa.mul(mb)?;
    let second_cap = qb.mul(ma)?;
    let floor = first_cap.add(second_cap)?.sub(cap)?;
    Ok(pa.add(pb)?.sub(Interval::point(1.0))?.lower <= p.upper
        && p.lower <= pa.upper.min(pb.upper)
        && p.lower.max(floor.lower) <= cross.upper
        && cross.lower <= cap.mul(p)?.upper.min(first_cap.upper).min(second_cap.upper)
        && cross.mul(cross)?.lower <= sa.mul(sb)?.upper)
}
