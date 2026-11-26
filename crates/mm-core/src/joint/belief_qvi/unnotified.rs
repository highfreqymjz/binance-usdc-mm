//! Anonymous, single-phase public receipts on a physical atom. Births are
//! physical jumps. The count law is the sparse mixture of the joint atoms,
//! including their Hawkes coordinates and execution state.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnnotifiedPublic {
    pub label: String,
    pub sweep: Option<SweepQuantity>,
    /// Number of exchangeable Bernoulli trials in this conditional cohort.
    pub count: u32,
    /// Binary64 parameter of (1-p+p*z)^count, conditional on this atom/theta.
    pub presence_bits: u64,
    /// Physical time at which the underlying jump occurred, stored as bits so
    /// the struct keeps deriving `Eq`/`Ord`. Age at a later time `t` is
    /// `f64::from_bits(birth_time_bits) - ...` decayed back to the event time
    /// before applying a delayed quantity correction (#328 item 2.3).
    pub birth_time_bits: u64,
}

impl UnnotifiedPublic {
    pub(super) fn presence(&self) -> f64 {
        f64::from_bits(self.presence_bits)
    }
    /// Physical time at which the underlying jump occurred.
    pub(super) fn birth_time(&self) -> f64 {
        f64::from_bits(self.birth_time_bits)
    }
    /// Age of the cohort at `current_time`: `current_time - birth_time`.
    /// Used when a true-quantity notification arrives to decay the memory jump
    /// back to the event's own time (#328 item 2.3).
    pub(super) fn age_at(&self, current_time: f64) -> f64 {
        current_time - self.birth_time()
    }
    /// Tilt the Bernoulli presence parameter by `e^{-z * g}` (the conditional
    /// mark excitation), normalizing by the Laplace transform `M(z)`:
    ///   p_r^{post} = p_r * e^{-z * g} / M(z).
    ///
    /// This is Section 4.3's tilted posterior: on receipt of the true
    /// quantity, the cohort's presence is reweighted by the likelihood of
    /// survival under the corrected jump width rather than kept at the prior.
    pub(super) fn tilt_presence(&mut self, g_bar: f64, z: f64, m_b: f64) -> Result<()> {
        if !z.is_finite() || z < 0.0 {
            return Err("invalid tilt argument".into());
        }
        if !m_b.is_finite() || m_b <= 0.0 {
            return Err("invalid Laplace normalization".into());
        }
        let p = self.presence();
        let tilt = (-z * g_bar).exp();
        // p^{post} = p * e^{-z*g} / M(z), then renormalize to [0,1]:
        //   p' = p * tilt / m_b
        //   p'' = p' / (1 - p + p')  (Bernoulli odds form)
        let p_tilted = p * tilt / m_b;
        let updated = if p_tilted <= 0.0 {
            0.0
        } else if p_tilted >= 1.0 {
            1.0
        } else {
            p_tilted / (1.0 - p + p_tilted)
        };
        if !(updated > 0.0 && updated <= 1.0) {
            return Err("tilted presence loses positive support".into());
        }
        self.presence_bits = updated.to_bits();
        Ok(())
    }
}

pub(super) fn merge_public_cohorts(items: &mut Vec<UnnotifiedPublic>) -> Result<()> {
    let mut write = 0;
    for read in 0..items.len() {
        if write > 0
            && items[write - 1].label == items[read].label
            && items[write - 1].sweep == items[read].sweep
            && items[write - 1].presence_bits == items[read].presence_bits
            && items[write - 1].birth_time_bits == items[read].birth_time_bits
        {
            items[write - 1].count = items[write - 1]
                .count
                .checked_add(items[read].count)
                .ok_or("public count overflow")?;
        } else {
            items.swap(write, read);
            write += 1;
        }
    }
    items.truncate(write);
    Ok(())
}

impl JointBranch {
    /// Apply thinning during an uncovered interval or PGF tilting during
    /// observed silence. Conditional on theta and the physical atom these
    /// transformations preserve independent Bernoulli cohorts. Each cohort is
    /// advanced by the shared interval `dt`; `birth_time` (recorded when the
    /// cohort was created in `add_count`) is retained so that a later
    /// true-quantity notification can decay the memory jump back to the
    /// event's own time (#328 item 2.3).
    pub(super) fn advance_public_counts(
        &mut self,
        rate: f64,
        dt: f64,
        silence: bool,
    ) -> Result<()> {
        if rate == 0.0 || dt == 0.0 || self.unnotified.is_empty() {
            return Ok(());
        }
        let hazard = positive_product(rate, dt)?;
        let survival = (-hazard).exp();
        let delivery = -(-hazard).exp_m1();
        let mut log_evidence = 0.0;
        for item in &mut self.unnotified {
            let p = item.presence();
            let retained = positive_product(p, survival)?;
            let updated = if silence {
                let log_z = if p == 1.0 {
                    -hazard
                } else if delivery < 0.5 {
                    (-positive_product(p, delivery)?).ln_1p()
                } else {
                    ((1.0 - p) + retained).ln()
                };
                log_evidence += f64::from(item.count) * log_z;
                if p == 1.0 {
                    1.0
                } else {
                    retained / ((1.0 - p) + retained)
                }
            } else {
                retained
            };
            if !(updated > 0.0 && updated <= 1.0) || updated == 1.0 && (!silence || p < 1.0) {
                return Err("anonymous PGF transformation loses positive support".into());
            }
            item.presence_bits = updated.to_bits();
        }
        if silence {
            let evidence = log_evidence.exp();
            if evidence == 0.0 {
                return Err("anonymous PGF silence evidence underflow".into());
            }
            self.mass = positive_product(self.mass, evidence)?;
        }
        // A common tilt is monotone. Rounded adjacent factors may coincide.
        merge_public_cohorts(&mut self.unnotified)
    }

    pub(super) fn validate_unnotified(&self, law: &JointLaw) -> Result<()> {
        if self.unnotified.is_empty() {
            return Ok(());
        }
        let supported = |u: &UnnotifiedPublic| {
            if let (Some(params), Some(sweep)) = (&law.fifo, u.sweep) {
                let (prefix, channel) = match sweep.side {
                    1 => ("tb:v", 0),
                    -1 => ("ts:v", 1),
                    _ => return false,
                };
                if sweep.channel != channel || sweep.lower < 1 || sweep.upper.is_some_and(|hi| hi < sweep.lower) {
                    return false;
                }
                // One cell, or a pooled run of unfilled cells inside the bin.
                return u.label.strip_prefix(prefix).and_then(|bin| bin.parse::<usize>().ok())
                    .and_then(|bin| params.cells[channel].get(bin))
                    .is_some_and(|cells| cells.first().is_some_and(|first| first.lower <= sweep.lower)
                        && cells.last().is_some_and(|last| last.upper
                            .is_none_or(|end| sweep.upper.is_some_and(|hi| hi <= end))));
            }
            law.cache.anonymous_public_labels.get_or_init(|| {
                law.events
                    .iter()
                    .filter(|event| law.fifo.is_none() || event.sweep.is_none())
                    .filter_map(|event| {
                        anonymous_label(law, event).map(|(label, sweep)| (label.to_owned(), sweep))
                    })
                    .collect()
            }).contains(&(u.label.clone(), u.sweep))
        };
        if self.unnotified.windows(2).any(|w| {
            (&w[0].label, w[0].sweep, w[0].presence_bits, w[0].birth_time_bits)
                >= (&w[1].label, w[1].sweep, w[1].presence_bits, w[1].birth_time_bits)
        }) || self.unnotified.iter().any(|u| {
            u.count == 0
                || !(u.presence() > 0.0 && u.presence() <= 1.0)
                || !u.birth_time().is_finite()
                || !supported(u)
        }) {
            return Err("invalid anonymous public receipt counts".into());
        }
        Ok(())
    }

    /// Decrement a matching receipt on a clone of the source atom and return
    /// its original multiplicity for the likelihood.
    pub(super) fn remove_public_receipt(&mut self, index: usize) -> f64 {
        let presence = self.unnotified[index].presence();
        let count = self.unnotified[index].count;
        if count == 1 {
            self.unnotified.remove(index);
        } else {
            self.unnotified[index].count -= 1;
        }
        f64::from(count) * presence
    }

    /// Cohorts sharing a label and quantity law have indistinguishable
    /// receipts. Their conditional PGF is differentiated as one product.
    pub(super) fn public_receipt_groups(
        &self,
    ) -> impl Iterator<Item = (usize, &[UnnotifiedPublic])> {
        let mut offset = 0;
        self.unnotified
            .chunk_by(|a, b| a.label == b.label && a.sweep == b.sweep)
            .map(move |group| {
                let start = offset;
                offset += group.len();
                (start, group)
            })
    }

    /// Normalize G'(z) by G'(1) within one observable receipt group.
    /// A Bernoulli product has real nonpositive roots. Its derivative retains
    /// count-1 copies of each root and has one root between adjacent distinct
    /// roots. In presence coordinates the new roots solve
    /// sum_i count_i * p_i / (q - p_i) = 0.
    /// This keeps repeated indistinguishable receipts in one product law.
    /// Root calculations are numerical and confer no error certification.
    pub(super) fn remove_public_receipt_group(&mut self, start: usize) -> Result<f64> {
        let first = self
            .unnotified
            .get(start)
            .ok_or("public receipt group absent")?;
        let end = start
            + self.unnotified[start..]
                .partition_point(|item| item.label == first.label && item.sweep == first.sweep);
        if end == start + 1 {
            return Ok(self.remove_public_receipt(start));
        }
        let group = &self.unnotified[start..end];
        let density: f64 = group
            .iter()
            .map(|item| f64::from(item.count) * item.presence())
            .sum();
        if !density.is_finite() || density <= 0.0 {
            return Err("invalid conditional PGF derivative normalization".into());
        }
        let mut residual = Vec::with_capacity(2 * group.len() - 1);
        for item in group.iter().filter(|item| item.count > 1) {
            let mut item = item.clone();
            item.count -= 1;
            residual.push(item);
        }
        for adjacent in group.windows(2) {
            let (mut lower, mut upper) = (adjacent[0].presence(), adjacent[1].presence());
            for _ in 0..128 {
                if lower.next_up() >= upper {
                    break;
                }
                // A geometric midpoint resolves subnormal/near-unit brackets
                // without requiring hundreds of arithmetic bisections.
                let geometric = ((lower.ln() + upper.ln()) * 0.5).exp();
                let middle = if geometric > lower && geometric < upper {
                    geometric
                } else {
                    lower + (upper - lower) * 0.5
                };
                if middle <= lower || middle >= upper {
                    break;
                }
                let scale = group
                    .iter()
                    .map(|item| (middle - item.presence()).abs())
                    .fold(f64::INFINITY, f64::min);
                let mut sum = 0.0;
                let mut compensation = 0.0;
                for item in group {
                    let delta = middle - item.presence();
                    let term = f64::from(item.count) * item.presence() * (scale / delta);
                    let adjusted = term - compensation;
                    let next = sum + adjusted;
                    compensation = (next - sum) - adjusted;
                    sum = next;
                }
                if sum > 0.0 {
                    lower = middle;
                } else {
                    upper = middle;
                }
            }
            if lower.next_up() < upper {
                return Err("conditional PGF derivative root did not converge".into());
            }
            let mut item = group[0].clone();
            item.count = 1;
            let presence = lower + (upper - lower) * 0.5;
            // An interior root is strictly below one. Rounding it to one
            // would erase the positive zero-count event from the PGF.
            if presence == 1.0 {
                return Err("conditional PGF derivative loses positive zero-count support".into());
            }
            item.presence_bits = presence.to_bits();
            residual.push(item);
        }
        residual.sort_unstable_by_key(|item| item.presence_bits);
        let mut merged: Vec<UnnotifiedPublic> = Vec::with_capacity(residual.len());
        for item in residual {
            if let Some(previous) = merged
                .last_mut()
                .filter(|p| p.presence_bits == item.presence_bits)
            {
                previous.count = previous
                    .count
                    .checked_add(item.count)
                    .ok_or("public count overflow")?;
            } else {
                merged.push(item);
            }
        }
        self.unnotified.splice(start..end, merged);
        Ok(density)
    }

    pub(super) fn unnotified_total(&self) -> Result<f64> {
        let count = self.unnotified.iter().try_fold(0_u64, |n, u| {
            n.checked_add(u64::from(u.count))
                .ok_or("public count overflow")
        })?;
        if count > 1 << 53 {
            return Err("public count exceeds exact floating-point integer range".into());
        }
        Ok(count as f64)
    }
}

pub(super) fn anonymous_label<'a>(
    law: &JointLaw,
    event: &'a PhysicalEventBinding,
) -> Option<(&'a str, Option<SweepQuantity>)> {
    // Without fills or a completion there is no identity to reconcile with a
    // later private receipt. Mode, wealth, path risk and order transport are
    // resolved by the original physical transition before counting its label.
    if event.fill_legs.is_empty()
        && event.completion.is_none()
        && law
            .delivery
            .hypotheses
            .iter()
            .all(|p| p.initial.as_slice() == [1.0])
    {
        event.public_label.as_deref().map(|s| (s, event.sweep))
    } else {
        None
    }
}

pub(super) fn add_count(
    counts: &mut Vec<UnnotifiedPublic>,
    (label, sweep): (&str, Option<SweepQuantity>),
    birth_time: f64,
) -> Result<()> {
    let birth_time_bits = birth_time.to_bits();
    match counts.binary_search_by(|u| {
        (
            u.label.as_str(),
            u.sweep,
            u.presence_bits,
            u.birth_time_bits,
        )
            .cmp(&(label, sweep, 1.0f64.to_bits(), birth_time_bits))
    }) {
        Ok(index) => {
            counts[index].count = counts[index]
                .count
                .checked_add(1)
                .ok_or("public count overflow")?;
        }
        Err(index) => counts.insert(
            index,
            UnnotifiedPublic {
                label: label.to_owned(),
                sweep,
                count: 1,
                presence_bits: 1.0f64.to_bits(),
                birth_time_bits,
            },
        ),
    }
    Ok(())
}

/// Positive Gauss–Legendre rule on [0,1]. Conditional on the first
/// arrival's clock coordinate x=exp(-rate*t), the residual joint PGF times
/// its density is polynomial in x of degree at most trials-1. Integrating
/// the *measure* at these nodes preserves every coefficient in exact arithmetic.
/// The floating point rule itself is not an outward-rounded certificate.
pub(super) fn arrival_rule(trials: usize, budget: usize) -> Result<Vec<(f64, f64)>> {
    let n = trials.div_ceil(2);
    if n == 0 || n > budget {
        return Err(qvi::COMPUTE_DEADLINE.into());
    }
    let mut nodes = Vec::with_capacity(n);
    for k in 0..n.div_ceil(2) {
        let mut root = (std::f64::consts::PI * (k as f64 + 0.75) / (n as f64 + 0.5)).cos();
        let mut converged = false;
        for _ in 0..32 {
            let (mut previous, mut value) = (0.0, 1.0);
            for j in 1..=n {
                (previous, value) = (
                    value,
                    ((2 * j - 1) as f64 * root * value - (j - 1) as f64 * previous) / j as f64,
                );
            }
            let slope = n as f64 * (previous - root * value) / (1.0 - root * root);
            let update = value / slope;
            if update.abs() <= 2.0 * f64::EPSILON {
                let weight = 1.0 / ((1.0 - root * root) * slope * slope);
                if !weight.is_finite() || weight <= 0.0 || root.abs() >= 1.0 {
                    break;
                }
                if n % 2 == 1 && k == n / 2 {
                    nodes.push((0.5, weight));
                } else {
                    nodes.push(((1.0 - root) * 0.5, weight));
                    nodes.push(((1.0 + root) * 0.5, weight));
                }
                converged = true;
                break;
            }
            root -= update;
        }
        if !converged {
            return Err("conditional PGF first-arrival quadrature failed".into());
        }
    }
    Ok(nodes)
}

pub(super) struct PublicClock {
    pub(super) some_receipt: f64,
}

impl PublicClock {
    pub(super) fn new(rate: f64, dt: f64, count: f64) -> Result<Self> {
        let exponent = positive_product(positive_product(rate, dt)?, count)?;
        let no_receipt = (-exponent).exp();
        let some_receipt = -(-exponent).exp_m1();
        if no_receipt == 0.0 || exponent > 0.0 && some_receipt == 0.0 {
            return Err("anonymous public delivery clock loses positive support".into());
        }
        Ok(Self { some_receipt })
    }
}
