//! Marked delivery rates and ownership of pending self-order reports.
use super::*;
use qvi::cell_enclosure::Interval;

#[derive(Clone, Copy)]
pub(super) enum DeliveryPacket<'a> {
    Private(
        Option<&'a DeliveredFillLeg>,
        Option<&'a DeliveredCommandCompletion>,
    ),
}
pub(super) struct DeliveryOwner<'a> {
    pending: usize,
    fill: Option<(usize, &'a DeliveredFillLeg)>,
    terminal: bool,
}
impl DeliveryOwner<'_> {
    pub(super) fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub(super) fn exact_destination(
        self,
        law: &JointLaw,
        source: &JointBranch,
    ) -> Result<JointBranch> {
        let mut next = source.clone();
        apply_private_receipt(law, &mut next, self.pending, self.fill, self.terminal)?;
        Ok(next)
    }
}
impl<'a> DeliveryPacket<'a> {
    pub(super) fn decode(
        law: &JointLaw,
        prior: &JointPosterior,
        obs: &'a JointObservation,
    ) -> Result<Option<Self>> {
        Ok(match obs {
            JointObservation::Private {
                legs, completions, ..
            } => {
                let (fresh, done) = private_innovation(law, prior, legs, completions)?;
                if fresh.is_empty() && done.is_empty() {
                    return Err("private packet has no fresh evidence".into());
                }
                Some(Self::Private(fresh.first().copied(), done.first().copied()))
            }
            _ => None,
        })
    }
    pub(super) fn label(self) -> &'a str {
        match self {
            Self::Private(Some(_), Some(_)) => "private:fill+completion",
            Self::Private(Some(_), None) => "private:fill",
            Self::Private(None, _) => "private:completion",
        }
    }
    pub(super) fn per_slot_cap(self, law: &JointLaw) -> f64 {
        match self {
            Self::Private(Some(_), _) => law
                .delivery
                .hypotheses
                .iter()
                .flat_map(|h| &h.private_rates)
                .copied()
                .fold(0.0, f64::max),
            Self::Private(None, _) => law
                .events
                .iter()
                .filter_map(|e| e.completion.as_ref())
                .flat_map(|c| c.rates_per_second.iter().flatten())
                .copied()
                .fold(0.0, f64::max),
        }
    }
    pub(super) fn visit_rates(
        self,
        law: &JointLaw,
        b: &JointBranch,
        i: usize,
        mut emit: impl FnMut(DeliveryOwner<'_>, Interval) -> Result<()>,
    ) -> Result<()> {
        let zero = Interval::point(0.0);
        match self {
            Self::Private(None, Some(c)) => {
                for (k, p) in b.pending.iter().enumerate() {
                    if completion_matches(p, c)
                        && let Some(contract) = eligible_completion(p, None)?
                    {
                        emit(
                            DeliveryOwner { pending: k, fill: None, terminal: true },
                            Interval::point(contract.rates_per_second[i][p.phase]),
                        )?;
                    }
                }
                Ok(())
            }
            Self::Private(Some(leg), completion) => {
                Model::visit_fill_owners(b, leg, completion, |k, l, p| {
                    let remaining = remaining_fill_atoms(&p.fills[l])?;
                    let mut total = zero;
                    let mut selected = zero;
                    for (q, w) in private_sizes(&law.delivery, remaining) {
                        total = total.add(Interval::point(w))?;
                        if q == leg.quantity_atoms {
                            selected = selected.add(Interval::point(w))?;
                        }
                    }
                    if selected.upper == 0.0 {
                        return Ok(());
                    }
                    let size = execution_bounds::probability(selected.div_positive(total)?)?;
                    let terminal = eligible_completion(p, Some((l, leg.quantity_atoms)))?;
                    let bundled =
                        Interval::point(terminal.map_or(0.0, |c| c.fill_probability[i][p.phase]));
                    let mark = if completion.is_some() {
                        bundled
                    } else {
                        execution_bounds::probability(Interval::point(1.0).sub(bundled)?)?
                    };
                    let rate = Interval::point(law.delivery.hypotheses[i].private_rates[p.phase])
                        .mul(size)?
                        .mul(mark)?;
                    emit(
                        DeliveryOwner { pending: k, fill: Some((l, leg)), terminal: completion.is_some() },
                        rate,
                    )
                })
            }
            Self::Private(None, None) => Err("empty private innovation".into()),
        }
    }
}

impl JointBranch {
    /// Pathwise ceiling for own-order delivery obligations.
    pub(super) fn delivery_slot_ceiling(&self) -> Option<usize> {
        self.pending.iter().try_fold(0_usize, |n, p| {
            n.checked_add(p.fills.len())?
                .checked_add(usize::from(p.completion.is_some()))
        })
    }
}
