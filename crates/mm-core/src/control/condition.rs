//! Fixed-book conditional flow shared by path observation and pricing.
use crate::{Result, joint::hawkes::{Memory, Parameters}};
use super::model::MarketLaw;

#[derive(Clone, Copy)]
pub(super) struct MarkMoments {
    pub lots: [f64; 2],
    pub strength: [f64; 2],
    pub packet: f64,
}

thread_local! {
    static MOMENTS: std::cell::RefCell<Option<(Parameters, MarkMoments)>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn moments(law: &MarketLaw) -> Result<MarkMoments> {
    // Check the actual law even for an unpublished candidate. The
    // geometric tail integral must not run per tick or per proposal.
    MOMENTS.with(|slot| {
        let mut cache = slot.borrow_mut();
        if let Some((previous, value)) = cache.as_ref()
            && previous == &law.parameters {
            return Ok(*value);
        }
        let p = &law.parameters;
        let [a, b] = p.channels.as_slice() else { return Err("expected two aggressor channels".into()); };
        let value = MarkMoments {
            lots: [a.marks.mean_lots()?, b.marks.mean_lots()?],
            strength: [a.marks.mean_strength(a.mark_scale)?, b.marks.mean_strength(b.mark_scale)?],
            packet: p.packet_mean()?,
        };
        *cache = Some((p.clone(), value));
        Ok(value)
    })
}

pub(crate) fn intensities(
    law: &MarketLaw, memory: &[Vec<f64>], features: &[f64],
) -> Result<(Vec<f64>, Vec<f64>)> {
    let p = &law.parameters;
    Memory::validate_coordinates(p, memory)?;
    let base = p.baseline(features)?;
    let rates = Memory::excited_rates(p, memory, base.clone())?;
    Ok((base, rates))
}

pub(super) fn coordinates(
    params: &Parameters, memory: &[Vec<f64>], base: &[f64],
    [lag, horizon_ns, release]: [u64; 3], moments: MarkMoments,
    [buy, sell]: [usize; 2], imbalance: f64,
) -> Result<[f64; 5]> {
    let lots = moments.lots;
    let [waiting, live, exit] = crate::joint::response::conditional_marks(
        params, memory, base, [lag, horizon_ns, release], moments.packet, moments.strength,
    )?;
    let pressure = |counts: [f64; 2], units: [f64; 2]| {
        let positive = counts[buy] * units[buy];
        let negative = counts[sell] * units[sell];
        (positive - negative) / (positive + negative)
    };
    let x = [
        pressure(waiting, [1.; 2]),
        ((live[buy] + live[sell]) / ((horizon_ns - lag) as f64 * 1e-9)).ln_1p(),
        pressure(live, lots),
        pressure(exit, lots),
        imbalance,
    ];
    if x.iter().any(|v| !v.is_finite()) { return Err("Unknown: nonfinite QR coordinate".into()); }
    Ok(x)
}
