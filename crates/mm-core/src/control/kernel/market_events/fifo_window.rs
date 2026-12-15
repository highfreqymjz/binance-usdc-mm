//! Conditional first-service submass before any public event. The clock
//! and Post phase path do not depend on silent depth. Uniform bounds hold
//! at every installation time and every first possible service time <= T.
//! No posterior point or independence across simultaneous prints is used.
use super::{Interval as I, Result};

#[derive(Clone,Copy)]
pub(super) struct Exposure {
    ahead: u64,
    end: u64,
    retained_mean: I,
    retained_var: I,
    births: I,
    no_birth: f64,
    unchanged: f64,
}

fn complement(x: I) -> Result<f64> {
    Ok(I::point(1.).sub(x)?.lower.max(0.))
}

// Cantelli on the valid side of the mean. The gap must be positive
// throughout the enclosure. Zero variance then certifies the full mass.
fn one_sided(gap: I, variance: I) -> Result<f64> {
    if gap.lower <= 0. { return Ok(0.); }
    if variance.upper == 0. { return Ok(1.); }
    let v = I::point(variance.upper);
    complement(v.div_positive(v.add(I::point(gap.lower).square()?)?)?)
}

impl Exposure {
    pub(super) fn new(ahead: u64, remaining: u64, ns: u64, joins: f64, removal: f64, odds: f64) -> Result<Self> {
        if remaining == 0 || !(joins >= 0. && removal >= 0. && odds > 0. && odds.is_finite()) {
            return Err("invalid latent queue law".into());
        }
        let end = ahead.checked_add(remaining).ok_or("FIFO capacity overflow")?;
        let t = I::from_integer(ns.into()).div_positive(I::point(1e9))?;
        let births = t.scale(joins)?;
        // Before activation the last unheld lot cannot leave. Afterwards
        // the total removal rate from A is at most kappa*max(1,w)*A,
        // by the exact odds split. Couple initial blockers from below
        // with a pure death process, and from above with A + all joins.
        let loss = t.scale(removal)?.scale(odds.max(1.))?;
        let a = I::from_integer(ahead.into());
        let survive = loss.scale(-1.)?.exp()?.probability()?;
        let retained_mean = a.mul(survive)?;
        let retained_var = retained_mean.mul(I::point(1.).sub(survive)?)?.max(I::point(0.));
        let no_birth = births.scale(-1.)?.exp()?.probability()?.lower;
        let unchanged = births.add(loss.mul(a)?)?.scale(-1.)?.exp()?.probability()?.lower;
        Ok(Self { ahead, end, retained_mean, retained_var, births, no_birth, unchanged })
    }

    pub(super) fn retained(self, served: u64) -> Result<f64> {
        if served == 0 { return Ok(1.); }
        let p = if served <= self.ahead {
            // No fill even if the blocker process loses A-served lots.
            let gap = self.retained_mean.sub(I::from_integer((served-1).into()))?;
            one_sided(gap,self.retained_var)?
        } else if served >= self.end {
            // Full service even with up to served-end additional arrivals.
            // A capped service represents a lower bound on the real draw.
            let threshold = I::from_integer(i128::from(served-self.end)+1);
            let gap = threshold.sub(self.births)?;
            one_sided(gap,self.births)?.max(self.no_birth)
                .max(complement(self.births.div_positive(threshold)?)?)
        } else {
            // An interior fill is identified only on a common submeasure
            // with the original ahead count.
            self.unchanged
        };
        Ok(p.max(self.unchanged).min(1.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_zero_time_retain_all_services() {
        for x in [Exposure::new(7,3,0,8.,12.,4.),Exposure::new(7,3,1000000,0.,0.,1.)] {
            let law = x.unwrap();
            for k in 0..20 {assert_eq!(law.retained(k).unwrap(),1.);}
        }
    }

    #[test]
    fn lower_mass_is_below_exact_birth_death_convolution() {
        // Enumerate survivors and a Poisson number of joins. In this
        // deliberately adverse process every join stays in front.
        for a in 0..12 {
            for b in [0.1_f64,1.,5.] {
                for death in [0.05_f64,0.5,2.] {
                    let law = Exposure::new(a,3,1_000_000_000,b,death,1.).unwrap();
                    let p = (-death).exp();
                    for v in 0..22u64 {
                        let mut exact = 0.;
                        let mut choose = 1.;
                        for j in 0..=a {
                            let mut prob = choose*p.powi(j as i32)*(1.-p).powi((a-j) as i32)*(-b).exp();
                            for k in 0..100 {
                                if v.saturating_sub(j+k).min(3)==v.saturating_sub(a).min(3) {exact+=prob;}
                                prob *= b/(k+1) as f64;
                            }
                            choose *= (a-j) as f64/(j+1) as f64;
                        }
                        assert!(law.retained(v).unwrap() <= exact+1e-12);
                    }
                }
            }
        }
    }
}
