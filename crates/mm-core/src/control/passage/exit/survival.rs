use super::{ServicePath, Survival};
#[derive(Default, Clone, Copy)]
struct Suffix {
    ms: u64,
    mass: f64,
    events: f64,
    weighted_ms: f64,
}

/// Weighted starts overlap. The denominator is exposure, not an independent sample count.
#[derive(Default)]
pub(super) struct Curve(Vec<Suffix>);
impl Curve {
    pub(super) fn build(
        spells: &[&[ServicePath]],
        first: &[[(usize, i64); 2]],
        first_ms: &[[u64; 2]],
        end: &[usize],
        s: usize,
    ) -> Option<Self> {
        let mut waits = vec![(0u64, false); spells.len()];
        let mut rows = Vec::with_capacity(spells.len());
        for j in (0..spells.len()).rev() {
            if end[j] <= j {
                continue;
            }
            let (next, served) = first[j][s];
            if next <= j || next > end[j] {
                return None;
            }
            let p = &spells[j][0];
            let last = &spells[next - 1][0];
            let elapsed = last
                .start_ms
                .checked_sub(p.start_ms)?
                .checked_add(last.duration_ms)?;
            // The other side moving does not restart our queue.
            let (more, event) = if served > 0 {
                (0, true)
            } else if next < end[j] {
                waits[next]
            } else {
                (0, false)
            };
            let ms = if served > 0 {
                let time = first_ms[j][s];
                if time == 0 || time > elapsed { return None; }
                time
            } else {
                elapsed.checked_add(more)?
            };
            waits[j] = (ms, event);
            rows.push(Suffix {
                ms,
                mass: p.weight,
                events: if event { p.weight } else { 0. },
                weighted_ms: ms as f64 * p.weight,
            });
        }
        rows.sort_unstable_by_key(|x| x.ms);
        let mut sum = Suffix::default();
        for x in rows.iter_mut().rev() {
            sum.mass += x.mass;
            sum.events += x.events;
            sum.weighted_ms += x.weighted_ms;
            *x = Suffix { ms: x.ms, ..sum };
        }
        Some(Self(rows))
    }
    pub(super) fn beyond(&self, horizon_ns: u64) -> Option<Survival> {
        let k = self.0.partition_point(|x| x.ms <= horizon_ns / 1_000_000);
        let r = self.0.get(k)?;
        let exposure = (r.weighted_ms - r.mass * (horizon_ns as f64 * 1e-6)) * 1e-3;
        if !(r.mass > 0. && exposure > 0. && exposure.is_finite()) {
            return None;
        }
        let mean = exposure / r.mass;
        let hazard = r.events / exposure;
        (mean.is_finite() && hazard.is_finite()).then_some(Survival {
            events_per_second: hazard,
            observed_excess_seconds: mean,
            censored_fraction: (1. - r.events / r.mass).clamp(0., 1.),
        })
    }
}
