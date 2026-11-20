//! Marked delivery rates on a physical/theta cell. Marginal path queries
//! consume the intensity only; a filtered FSP row also consumes its owner.
use super::*;
use qvi::cell_enclosure::Interval;

#[derive(Clone, Copy)]
pub(super) enum PublicOwner<'a> {
    Anonymous(usize, &'a [UnnotifiedPublic]),
    Pending(usize, (u64, u64)),
}
impl PublicOwner<'_> {
    pub(super) fn destination(self, source: &JointBranch) -> Result<(JointBranch, usize, f64)> {
        let mut next = source.clone();
        let (phase, count) = match self {
            Self::Anonymous(index, _) => (0, next.remove_public_receipt_group(index)?),
            Self::Pending(k, range) => {
                let p = &mut next.pending[k];
                p.public_received = true;
                p.public_range = Some(range);
                let phase = p.phase;
                next.pending.retain(pending_notification_unresolved);
                (phase, 1.0)
            }
        };
        Ok((next, phase, count))
    }
}
#[derive(Clone, Copy)]
pub(super) enum DeliveryPacket<'a> {
    Public(&'a str, &'a crate::facts::PublicTrade),
    Private(
        Option<&'a DeliveredFillLeg>,
        Option<&'a DeliveredCommandCompletion>,
    ),
}
pub(super) enum DeliveryOwner<'a> {
    Public(PublicOwner<'a>),
    Private(usize, Option<(usize, &'a DeliveredFillLeg)>, bool),
}
impl DeliveryOwner<'_> {
    pub(super) fn exact_destination(
        self,
        law: &JointLaw,
        source: &JointBranch,
    ) -> Result<JointBranch> {
        match self {
            Self::Public(owner) => {
                // The interval count derivative is sufficient for the density;
                // it is NOT an enclosure for the normalized derivative roots.
                if let PublicOwner::Anonymous(_, g) = owner
                    && (g.len() != 1 || g[0].presence() != 1.0)
                {
                    return Err("CME public destination needs exact count decrement".into());
                }
                Ok(owner.destination(source)?.0)
            }
            Self::Private(k, fill, terminal) => {
                let mut next = source.clone();
                apply_private_receipt(law, &mut next, k, fill, terminal)?;
                Ok(next)
            }
        }
    }
}
impl<'a> DeliveryPacket<'a> {
    pub(super) fn decode(
        law: &JointLaw,
        prior: &JointPosterior,
        obs: &'a JointObservation,
    ) -> Result<Option<Self>> {
        Ok(match obs {
            JointObservation::Public {
                label,
                trade,
                identity,
            } => {
                if identity.receive_ns != trade.receive_ns {
                    return Err("aggregate trade and receipt clock differ".into());
                }
                Some(Self::Public(label, trade))
            }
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
            Self::Public(label, _) => label,
            Self::Private(Some(_), Some(_)) => "private:fill+completion",
            Self::Private(Some(_), None) => "private:fill",
            Self::Private(None, _) => "private:completion",
        }
    }
    pub(super) fn per_slot_cap(self, law: &JointLaw) -> f64 {
        match self {
            Self::Public(..) => law
                .delivery
                .hypotheses
                .iter()
                .flat_map(|h| &h.public_rates)
                .copied()
                .fold(0.0, f64::max),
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
    /// `z` is survival of one phase-zero public clock up to the actual receipt
    /// time. On this no-hidden-jump path, conditional occupancy per trial is
    /// p*z/(1-p+p*z). This weights G' without constructing its roots.
    pub(super) fn visit_rates(
        self,
        law: &JointLaw,
        b: &JointBranch,
        i: usize,
        z: Interval,
        mut emit: impl FnMut(DeliveryOwner<'_>, Interval) -> Result<()>,
    ) -> Result<()> {
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        match self {
            Self::Public(label, trade) => Model::public_sources(
                law,
                b,
                label,
                trade,
                |sweep| {
                    let p = sweep.likelihood_enclosure(law, trade)?;
                    Ok((p.upper > 0.0).then_some(p))
                },
                |owner, mark| {
                    let (phase, multiplicity) = match owner {
                        PublicOwner::Pending(k, _) => (b.pending[k].phase, one),
                        PublicOwner::Anonymous(_, group) => {
                            let mut n = zero;
                            for g in group {
                                let p = Interval::point(g.presence());
                                let tilted = if p == one {
                                    one
                                } else if z == one {
                                    p
                                } else {
                                    let pz = p.mul(z)?;
                                    cme_fsp::probability(pz.div_positive(one.sub(p)?.add(pz)?)?)?
                                };
                                n = n.add(Interval::point(f64::from(g.count)).mul(tilted)?)?;
                            }
                            (0, n)
                        }
                    };
                    let r = Interval::point(law.delivery.hypotheses[i].public_rates[phase])
                        .mul(multiplicity)?
                        .mul(mark)?;
                    emit(DeliveryOwner::Public(owner), r)
                },
            ),
            Self::Private(None, Some(c)) => {
                for (k, p) in b.pending.iter().enumerate() {
                    if completion_matches(p, law, c)
                        && let Some(contract) = eligible_completion(law, p, None)?
                    {
                        emit(
                            DeliveryOwner::Private(k, None, true),
                            Interval::point(contract.rates_per_second[i][p.phase]),
                        )?;
                    }
                }
                Ok(())
            }
            Self::Private(Some(leg), completion) => {
                Model::visit_fill_owners(law, b, leg, completion, |k, l, p| {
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
                    let size = cme_fsp::probability(selected.div_positive(total)?)?;
                    let terminal = eligible_completion(law, p, Some((l, leg.quantity_atoms)))?;
                    let bundled =
                        Interval::point(terminal.map_or(0.0, |c| c.fill_probability[i][p.phase]));
                    let mark = if completion.is_some() {
                        bundled
                    } else {
                        cme_fsp::probability(one.sub(bundled)?)?
                    };
                    let rate = Interval::point(law.delivery.hypotheses[i].private_rates[p.phase])
                        .mul(size)?
                        .mul(mark)?;
                    emit(
                        DeliveryOwner::Private(k, Some((l, leg)), completion.is_some()),
                        rate,
                    )
                })
            }
            Self::Private(None, None) => Err("empty private innovation".into()),
        }
    }
}

impl JointBranch {
    /// Pathwise ceiling, including all trials in a conditional PGF.
    pub(super) fn delivery_slot_ceiling(&self) -> Option<usize> {
        let n = self.unnotified.iter().try_fold(0_usize, |n, g| {
            n.checked_add(usize::try_from(g.count).ok()?)
        })?;
        self.pending.iter().try_fold(n, |n, p| {
            n.checked_add(p.fills.len())?
                .checked_add(usize::from(p.completion.is_some()))?
                .checked_add(usize::from(!p.public_received && !p.public_lost))
        })
    }
}
