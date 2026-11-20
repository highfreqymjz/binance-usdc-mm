//! Anonymous, single-phase public receipts on a physical atom. Births are
//! physical jumps. The count law is the sparse mixture of the joint atoms,
//! including their Hawkes coordinates and execution state.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::BinaryHeap;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnnotifiedPublic {
    pub label: String,
    pub sweep: Option<SweepQuantity>,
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
                .filter_map(|event| {
                    anonymous_label(law, event).map(|(label, sweep)| (label.to_owned(), sweep))
                })
                .collect()
        });
        if self
            .unnotified
            .windows(2)
            .any(|w| (&w[0].label, w[0].sweep) >= (&w[1].label, w[1].sweep))
            || self
                .unnotified
                .iter()
                .any(|u| u.count == 0 || !labels.contains(&(u.label.clone(), u.sweep)))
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
) -> Result<()> {
    match counts.binary_search_by(|u| (u.label.as_str(), u.sweep).cmp(&(label, sweep))) {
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

pub(super) struct GapCounts {
    outcomes: Vec<(Vec<UnnotifiedPublic>, f64)>,
    projected: bool,
}

impl GapCounts {
    pub(super) fn accumulate(
        &self,
        mut destination: JointBranch,
        birth: Option<(&str, Option<SweepQuantity>)>,
        measure: &mut JointBranchMeasure,
    ) -> Result<()> {
        let original = destination.mass;
        let mut retained = Interval::point(0.0);
        for (counts, probability) in &self.outcomes {
            destination.unnotified.clone_from(counts);
            if let Some(label) = birth {
                add_count(&mut destination.unnotified, label)?;
            }
            destination.mass = if self.projected {
                let lower = lower_product(original, *probability)?;
                retained = retained.add(Interval::point(lower))?;
                lower
            } else {
                positive_product(original, *probability)?
            };
            if destination.mass > 0.0 {
                measure.insert(destination.clone())?;
            }
        }
        if self.projected {
            let mut tail = Interval::point(original).sub(retained)?;
            tail.lower = tail.lower.max(0.0);
            measure.escape(tail)?;
        }
        Ok(())
    }
}

fn lower_product(a: f64, b: f64) -> Result<f64> {
    Ok(Interval::point(a).mul(Interval::point(b))?.lower.max(0.0))
}

// Contiguous coefficients of a sub-probability generating polynomial. Each
// coefficient is a lower bound at its actual integer survivor count.
struct CountWindow {
    first: u32,
    mass: Vec<f64>,
}

impl CountWindow {
    fn convolve(&self, other: &Self, limit: usize) -> Result<Self> {
        let width = self
            .mass
            .len()
            .checked_add(other.mass.len() - 1)
            .ok_or("public count convolution width overflow")?;
        let mut mass = vec![0.0; width];
        for (i, &left) in self.mass.iter().enumerate() {
            for (j, &right) in other.mass.iter().enumerate() {
                let term = lower_product(left, right)?;
                mass[i + j] = Interval::point(mass[i + j])
                    .add(Interval::point(term))?
                    .lower
                    .max(0.0);
            }
        }
        // The placement only determines precision. Every omitted coefficient
        // and all downward rounding are charged by the final row complement.
        let mut start = 0;
        let mut end = width;
        while end - start > limit {
            if mass[start] < mass[end - 1] {
                start += 1;
            } else {
                end -= 1;
            }
        }
        let first = self
            .first
            .checked_add(other.first)
            .and_then(|x| x.checked_add(u32::try_from(start).ok()?))
            .ok_or("public survivor count overflow")?;
        Ok(Self {
            first,
            mass: mass[start..end].to_vec(),
        })
    }

    fn binomial(mut count: u32, survival: f64, delivery: f64, limit: usize) -> Result<Self> {
        let mut result = Self {
            first: 0,
            mass: vec![1.0],
        };
        let mut power = Self {
            first: 0,
            mass: vec![delivery, survival],
        };
        while count != 0 {
            if count & 1 != 0 {
                result = result.convolve(&power, limit)?;
            }
            count >>= 1;
            if count != 0 {
                power = power.convolve(&power, limit)?;
            }
        }
        Ok(result)
    }
}

// Merge monotone rows of the conditional product. A new row can enter
// only after the previous row's head was visited, so the frontier is bounded
// by the number of retained outcomes even when the product is much larger.
fn retain_count_product(
    prefixes: &[(Vec<UnnotifiedPublic>, f64)],
    counts: &[(u32, f64)],
    item: &UnnotifiedPublic,
    maximum: usize,
) -> Result<Vec<(Vec<UnnotifiedPublic>, f64)>> {
    let mut frontier = BinaryHeap::new();
    let candidate = |row: usize, column: usize| -> Result<_> {
        let mass = lower_product(prefixes[row].1, counts[column].1)?;
        // Nonnegative finite f64 bits sort in numerical order.
        Ok((mass.to_bits(), std::cmp::Reverse((row, column))))
    };
    if !prefixes.is_empty() && !counts.is_empty() {
        frontier.push(candidate(0, 0)?);
    }
    let mut retained = Vec::new();
    while retained.len() < maximum {
        let Some((bits, std::cmp::Reverse((row, column)))) = frontier.pop() else {
            break;
        };
        let mass = f64::from_bits(bits);
        if mass == 0.0 {
            break;
        }
        let mut prefix = prefixes[row].0.clone();
        let count = counts[column].0;
        if count != 0 {
            prefix.push(UnnotifiedPublic {
                label: item.label.clone(),
                sweep: item.sweep,
                count,
            });
        }
        retained.push((prefix, mass));
        if column + 1 < counts.len() {
            frontier.push(candidate(row, column + 1)?);
        }
        if column == 0 && row + 1 < prefixes.len() {
            frontier.push(candidate(row + 1, 0)?);
        }
    }
    Ok(retained)
}

fn projected_gap_counts(
    source: &[UnnotifiedPublic],
    rate: f64,
    dt: f64,
    maximum: usize,
) -> Result<GapCounts> {
    let (survival, holding) = first_arrival::stopped_clock(Interval::point(rate), dt)?;
    let delivery = lower_product(rate, holding.lower.max(0.0))?;
    let mut outcomes = vec![(Vec::new(), 1.0)];
    for item in source {
        let marginal =
            CountWindow::binomial(item.count, survival.lower.max(0.0), delivery, maximum)?;
        let mut counts = marginal
            .mass
            .into_iter()
            .enumerate()
            .map(|(index, mass)| {
                let count = marginal
                    .first
                    .checked_add(u32::try_from(index).map_err(|_| "public count overflow")?)
                    .ok_or("public count overflow")?;
                Ok((count, mass))
            })
            .collect::<Result<Vec<_>>>()?;
        counts.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        outcomes = retain_count_product(&outcomes, &counts, item, maximum)?;
        if outcomes.is_empty() {
            break;
        }
    }
    Ok(GapCounts {
        outcomes,
        projected: true,
    })
}

/// Transform the source counts by G(1-p+pz) when a source gap hides delivery.
/// Each result shares the same physical state. Only pre-existing messages are
/// eligible to depart in the released split step.
pub(super) fn gap_counts(
    source: &[UnnotifiedPublic],
    rate: f64,
    dt: f64,
    maximum: usize,
    bounded: bool,
) -> Result<Option<GapCounts>> {
    if source.is_empty() || rate == 0.0 || dt == 0.0 {
        return Ok(None);
    }
    if maximum == 0 {
        return Err("zero public gap count capacity".into());
    }
    let fits = source
        .iter()
        .try_fold(1usize, |width, item| {
            width
                .checked_mul(usize::try_from(item.count).ok()?.checked_add(1)?)
                .filter(|n| *n <= maximum)
        })
        .is_some();
    if bounded && !fits {
        return projected_gap_counts(source, rate, dt, maximum).map(Some);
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
                        sweep: item.sweep,
                        count,
                    });
                }
                next.push((counts, positive_product(weight, probability)?));
            }
        }
        outcomes = next;
    }
    Ok(Some(GapCounts {
        outcomes,
        projected: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_gap_keeps_joint_modes_across_labels() {
        let counts = vec![
            UnnotifiedPublic {
                label: "a".into(),
                sweep: None,
                count: 1,
            },
            UnnotifiedPublic {
                label: "b".into(),
                sweep: None,
                count: 1,
            },
        ];
        let row = gap_counts(&counts, 1.0, 0.5, 2, true).unwrap().unwrap();
        assert!(row.projected);
        assert_eq!(row.outcomes.len(), 2);
        assert_eq!(row.outcomes[0].0, counts);
        assert_eq!(row.outcomes[1].0.len(), 1);
        let survival = (-0.5_f64).exp();
        let retained: f64 = row.outcomes.iter().map(|(_, mass)| mass).sum();
        // The largest two cells retain P(one particular source survives).
        // The previous per-label division retained only one joint cell.
        assert!(retained <= survival);
        assert!(retained > survival - 1e-12);
    }
}
