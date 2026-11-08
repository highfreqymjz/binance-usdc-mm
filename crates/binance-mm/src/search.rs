use binance_protocol::Result;
#[derive(Debug)]
pub struct Solution {
    pub lots: i64,
    pub value: f64,
    pub evaluated: u64,
    pub complete: bool,
}
/// Exhaustive legal integer domain reference; no concavity or amount buckets assumed.
/// Production joint anytime solver must be compared with this reference.
pub fn integer_reference(
    min: i64,
    max: i64,
    budget: u64,
    mut value: impl FnMut(i64) -> Result<Option<f64>>,
) -> Result<Solution> {
    if min < 0 || max < min || budget == 0 {
        return Err("invalid search domain".into());
    }
    let mut best: Option<Solution> = None;
    let mut count = 0;
    for n in min..=max {
        if count == budget {
            break;
        }
        count += 1;
        if let Some(v) = value(n)? {
            if !v.is_finite() {
                return Err("non-finite objective".into());
            }
            if best.as_ref().is_none_or(|s| v > s.value) {
                best = Some(Solution {
                    lots: n,
                    value: v,
                    evaluated: 0,
                    complete: false,
                })
            }
        }
    }
    let mut best = best.ok_or("no feasible incumbent")?;
    best.evaluated = count;
    best.complete = i128::from(count) == i128::from(max) - i128::from(min) + 1;
    Ok(best)
}
