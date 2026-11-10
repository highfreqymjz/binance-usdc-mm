//! Exact finite queue posterior reference conditional on a supplied joint transition.
use binance_protocol::Result;
use std::collections::BTreeMap;
#[derive(Clone, Debug)]
pub struct QueueBelief {
    pub mass: BTreeMap<(i64, i64), f64>,
}
impl QueueBelief {
    pub fn new(mass: BTreeMap<(i64, i64), f64>) -> Result<Self> {
        let mut b = Self { mass };
        b.normalize()?;
        Ok(b)
    }
    fn normalize(&mut self) -> Result<()> {
        if self.mass.is_empty()
            || self
                .mass
                .iter()
                .any(|((a, r), p)| *a < 0 || *r < 0 || !p.is_finite() || *p < 0.)
        {
            return Err("invalid queue support".into());
        }
        let z: f64 = self.mass.values().sum();
        if !z.is_finite() || z <= 0. {
            return Err("impossible queue evidence".into());
        }
        for p in self.mass.values_mut() {
            *p /= z
        }
        Ok(())
    }
    /// Each service quantity is one shared mechanical event; output includes fill amount.
    pub fn consume(
        &mut self,
        service: i64,
        observed_fill: Option<i64>,
    ) -> Result<BTreeMap<i64, f64>> {
        if service < 0 || observed_fill.is_some_and(|f| f < 0) {
            return Err("invalid queue service".into());
        }
        let mut next = BTreeMap::new();
        let mut fills = BTreeMap::new();
        for (&(ahead, remaining), &p) in &self.mass {
            let f = remaining.min(service.saturating_sub(ahead).max(0));
            if observed_fill.is_some_and(|known| known != f) {
                continue;
            }
            *next
                .entry(((ahead - service).max(0), remaining - f))
                .or_insert(0.) += p;
            *fills.entry(f).or_insert(0.) += p;
        }
        let b = Self::new(next)?;
        let z: f64 = fills.values().sum();
        for p in fills.values_mut() {
            *p /= z
        }
        *self = b;
        Ok(fills)
    }
    /// Caller supplies the conditional cancellation split, not a fixed 0/50/100% rule.
    pub fn cancel_ahead(&mut self, splits: &[(i64, f64)]) -> Result<()> {
        if splits.is_empty()
            || splits
                .iter()
                .any(|(n, p)| *n < 0 || !p.is_finite() || *p < 0.)
        {
            return Err("invalid cancellation distribution".into());
        }
        let mut next = BTreeMap::new();
        for (&(a, r), &p) in &self.mass {
            for &(n, w) in splits {
                if n > a {
                    return Err("cancellation exceeds conditional ahead support".into());
                }
                *next.entry((a - n, r)).or_insert(0.) += p * w
            }
        }
        *self = Self::new(next)?;
        Ok(())
    }
}
