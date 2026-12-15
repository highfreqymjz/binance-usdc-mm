//! Continuous marked Hawkes domination at a merged decision root.
//! See LOCAL_KERNEL, "合并条件单元的现金界". All rates are per second.
use super::{ConditionLeaves, ConditionPartition, Parameters, Result, SolverWork, leaf_multipliers};
use crate::control::interval::Interval;

#[derive(Clone, Copy)]
pub(crate) struct Projection {
    pub memory_mass: f64,
    pub mean: f64,
    pub rms: f64,
}

// Integrated excitation left by the observed prefix. No baseline features
// are frozen for the bound: the QR caps cover every subsequent book.
fn memory_mass(law: &Parameters, h: &[Vec<f64>]) -> Result<f64> {
    let mut mass = Interval::point(0.);
    if h.len() != law.channels.len() || h.iter().any(|row| row.len() != law.beta.len()
        || row.iter().any(|v| !v.is_finite() || *v < 0.))
    {
        return Err("Unknown: invalid Hawkes prefix".into());
    }
    for row in &law.excitation {
        for (source, memory) in row.iter().zip(h) {
            for ((&a, &value), &beta) in source.iter().zip(memory).zip(&law.beta) {
                mass = mass.add(Interval::point(value).scale(a)?.div_positive(Interval::point(beta))?)?;
            }
        }
    }
    Ok(mass.upper)
}

pub(crate) fn check_memory(law: &Parameters, h: &[Vec<f64>], bound: f64) -> Result<()> {
    if !bound.is_finite() || bound < 0. || memory_mass(law, h)? > bound {
        return Err("Unknown: current Hawkes excitation exceeds the merged release bound".into());
    }
    Ok(())
}

pub(crate) fn merged(
    model: &crate::control::model::Model, proposed: &ConditionPartition,
    h: &[Vec<f64>], seconds: f64, work: &mut dyn SolverWork,
) -> Result<Projection> {
    let law = &model.market.parameters;
    let mut calibration = 1.0_f64;
    // Include the original leaf calibration as well as the pooled law.
    // Compound packets have no singleton Gamma-Poisson correction.
    if law.packet_sizes.last().is_some_and(|p| p.0 == 1) {
        let before = work.held_bytes();
        let result = (|| -> Result<()> {
            let leaves = ConditionLeaves::from_evidence(law, &model.market.conditional_exposure, proposed, work)?;
            for c in leaf_multipliers(&leaves, law, work)?.into_iter().flatten() {
                if !c.is_finite() || c < 0. {
                    return Err("Unknown: invalid pre-merge calibration".into());
                }
                calibration = calibration.max(c);
            }
            Ok(())
        })();
        // Only the scalar maximum survives, including on early refusal.
        work.release_scratch(work.held_bytes().saturating_sub(before));
        result?;
    }
    count_bound(law, h, seconds, calibration, work)
}

fn count_bound(
    law: &Parameters, h: &[Vec<f64>], seconds: f64, calibration: f64, work: &mut dyn SolverWork,
) -> Result<Projection> {
    if !seconds.is_finite() || seconds <= 0. {
        return Err("Unknown: invalid Hawkes projection duration".into());
    }
    let memory_mass = memory_mass(law, h)?;
    let t = Interval::point(seconds);
    let mut immigrants = Interval::point(memory_mass);
    for channel in &law.channels {
        immigrants = immigrants.add(t.scale(channel.cap)?)?;
    }
    let b = immigrants.scale(calibration)?;
    let (packets, labels) = law.packet_totals()?;
    let total = Interval::from_integer(packets.into());
    let mean = Interval::from_integer(labels.into()).div_positive(total)?;
    let mut second = Interval::point(0.);
    work.charge(law.packet_sizes.len())?;
    for &(k, count) in &law.packet_sizes {
        second = second.add(Interval::from_integer(k.into()).square()?
            .mul(Interval::from_integer(count.into()))?)?;
    }
    let second = second.div_positive(total)?;
    let one = Interval::point(1.);
    let mut discount = 0.;
    loop {
        let n = law.channels.len();
        work.charge(n.saturating_mul(n).saturating_mul(law.beta.len()).saturating_add(1))?;
        // Each individual label can choose the worst source, even given
        // every other direction, size, fill and response in its packet.
        let mut gain = 0.0_f64;
        for j in 0..n {
            let mut column = Interval::point(0.);
            for row in &law.excitation {
                for (&a, &beta) in row[j].iter().zip(&law.beta) {
                    let decay = Interval::point(beta);
                    column = column.add(decay.div_positive(decay.add(Interval::point(discount))?)?.scale(a)?)?;
                }
            }
            gain = gain.max(column.upper);
        }
        let slack = one.sub(mean.scale(gain)?.scale(calibration)?)?;
        let undo = t.scale(discount)?.exp()?;
        if slack.lower > 0. {
            // For Y = sum K exp(-d t), A = discounted compensator of
            // packets, A <= b + gain*c*Y. M = Y - E[K] A has
            // E M² <= E[K²] E A. Localize at n packets, then use Fatou.
            let drift = mean.mul(b)?;
            let noise = second.mul(b)?.div_positive(slack)?.max(Interval::point(0.)).sqrt()?;
            let labels_rms = drift.add(noise)?.div_positive(slack)?;
            // Count packets, since the price jump already includes K_max.
            // Their compensated unit jumps have variance at most E A.
            let arrivals = b.div_positive(slack)?.max(Interval::point(0.));
            let packets_rms = b.add(labels_rms.scale(gain)?.scale(calibration)?)?
                .add(arrivals.sqrt()?)?;
            return Ok(Projection {
                memory_mass,
                mean: undo.mul(arrivals)?.upper,
                rms: undo.mul(packets_rms)?.upper,
            });
        }
        // A stable matrix need not contract in the unweighted column
        // norm. Discount by successive powers of two in horizon units.
        discount = if discount == 0. { one.div_positive(t)?.upper } else { discount * 2. };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::condition::tests::law;

    #[test]
    fn one_compound_arrival_has_one_price_clock() {
        let mut p = law(0.);
        p.packet_sizes = vec![(1, 1), (7, 1)];
        let b = count_bound(&p, &[vec![0.]], 1., 1., &mut usize::MAX.clone()).unwrap();
        assert!(b.mean >= 1. && b.mean < 1. + 1e-12);
        assert!(b.rms >= 2_f64.sqrt() && b.rms < 2. + 1e-12);
    }

    #[test]
    fn reuse_follows_integrated_excitation_and_discount_handles_large_gain() {
        let p = law(0.5);
        let b = count_bound(&p, &[vec![4.]], 1., 2., &mut usize::MAX.clone()).unwrap();
        assert!(b.memory_mass >= 1. && b.rms.is_finite() && b.rms >= b.mean);
        check_memory(&p, &[vec![3.]], b.memory_mass).unwrap();
        assert!(check_memory(&p, &[vec![5.]], b.memory_mass).is_err());
        assert!(check_memory(&p, &[vec![f64::NAN]], b.memory_mass).is_err());
    }
}
