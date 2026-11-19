//! Anonymous, single-phase public receipts on a physical atom. Births are
//! physical jumps. The count law is the sparse mixture of the joint atoms,
//! including their Hawkes coordinates and execution state.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnnotifiedPublic {
    pub label: String,
    pub count: u32,
}

impl JointBranch {
    pub(super) fn validate_unnotified(&self, law: &JointLaw) -> Result<()> {
        if self.unnotified.is_empty() {
            return Ok(());
        }
        let labels = law.cache.anonymous_public_labels.get_or_init(|| {
            law.events
                .iter()
                .filter_map(|event| anonymous_label(law, event).map(str::to_owned))
                .collect()
        });
        if self.unnotified.windows(2).any(|w| w[0].label >= w[1].label)
            || self
                .unnotified
                .iter()
                .any(|u| u.count == 0 || !labels.contains(&u.label))
        {
            return Err("invalid anonymous public receipt counts".into());
        }
        Ok(())
    }

    /// Decrement a matching receipt on a clone of the source atom and return
    /// its original multiplicity for the likelihood.
    pub(super) fn remove_public_receipt(&mut self, index: usize) -> u32 {
        let count = self.unnotified[index].count;
        if count == 1 {
            self.unnotified.remove(index);
        } else {
            self.unnotified[index].count -= 1;
        }
        count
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
) -> Option<&'a str> {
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
        event.public_label.as_deref()
    } else {
        None
    }
}

pub(super) fn add_count(counts: &mut Vec<UnnotifiedPublic>, label: &str) -> Result<()> {
    match counts.binary_search_by(|u| u.label.as_str().cmp(label)) {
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
                count: 1,
            },
        ),
    }
    Ok(())
}

pub(super) struct PublicClock {
    pub(super) no_receipt: f64,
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
        Ok(Self {
            no_receipt,
            some_receipt,
        })
    }
}

/// Transform the source counts by G(1-p+pz) when a source gap hides delivery.
/// Each result shares the same physical state. Only pre-existing messages are
/// eligible to depart in the released split step.
pub(super) fn gap_counts(
    source: &[UnnotifiedPublic],
    rate: f64,
    dt: f64,
    maximum: usize,
) -> Result<Option<Vec<(Vec<UnnotifiedPublic>, f64)>>> {
    if source.is_empty() || rate == 0.0 || dt == 0.0 {
        return Ok(None);
    }
    let clock = positive_product(rate, dt)?;
    let survival = (-clock).exp();
    let delivery = -(-clock).exp_m1();
    if survival == 0.0 || delivery == 0.0 {
        return Err("anonymous public gap clock loses positive support".into());
    }
    let mut outcomes = vec![(Vec::new(), 1.0)];
    for item in source {
        let support = usize::try_from(u64::from(item.count) + 1)
            .map_err(|_| "public gap count support overflow")?;
        let size = outcomes
            .len()
            .checked_mul(support)
            .filter(|n| *n <= maximum)
            .ok_or_else(|| {
                format!(
                    "{}: anonymous public gap count support exceeds {maximum}",
                    qvi::COMPUTE_DEADLINE
                )
            })?;
        // Positive binomial recursion. Start on the side whose zero-count
        // probability is larger. An unrepresentable positive atom fails the
        // entire update rather than being rounded away and renormalized.
        let retain_is_common = survival >= delivery;
        let (common, rare) = if retain_is_common {
            (survival, delivery)
        } else {
            (delivery, survival)
        };
        let common_log = if retain_is_common {
            -clock
        } else {
            (-survival).ln_1p()
        };
        let mut mass = (f64::from(item.count) * common_log).exp();
        let mut marginal = Vec::with_capacity(support);
        for rare_count in 0..=item.count {
            if mass <= 0.0 || !mass.is_finite() {
                return Err("anonymous public gap atom loses positive support".into());
            }
            let common_count = item.count - rare_count;
            marginal.push((
                if retain_is_common {
                    common_count
                } else {
                    rare_count
                },
                mass,
            ));
            if common_count > 0 {
                mass = positive_product(
                    mass,
                    (f64::from(common_count) / (f64::from(rare_count) + 1.0)) * (rare / common),
                )?;
            }
        }
        let mut next = Vec::with_capacity(size);
        for (prefix, weight) in outcomes {
            for &(count, probability) in &marginal {
                let mut counts = prefix.clone();
                if count > 0 {
                    counts.push(UnnotifiedPublic {
                        label: item.label.clone(),
                        count,
                    });
                }
                next.push((counts, positive_product(weight, probability)?));
            }
        }
        outcomes = next;
    }
    Ok(Some(outcomes))
}
