//! Shared market identity, stable semantic hashes and legal action compilation.
use crate::Result;
use serde::{Deserialize, Serialize};

pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(|e| e.to_string())?)
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub venue: String,
    pub account: String,
    pub instrument: String,
    pub settlement_currency: String,
    pub rules_version: u64,
    pub model_version: u64,
    pub mandate_version: u64,
}
impl Identity {
    /// Strategy parameter versions do not change exchange/account/rule facts.
    pub fn same_market_rules(&self, other: &Self) -> bool {
        self.venue == other.venue
            && self.account == other.account
            && self.instrument == other.instrument
            && self.settlement_currency == other.settlement_currency
            && self.rules_version == other.rules_version
            && self.mandate_version == other.mandate_version
    }
    pub fn validate(&self) -> Result<()> {
        if [
            &self.venue,
            &self.account,
            &self.instrument,
            &self.settlement_currency,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err("incomplete core market identity".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub plan: super::control::Plan,
}

pub fn compile_candidates(
    domain: &super::action_domain::Domain,
    maximum_points: usize,
) -> Result<Vec<Candidate>> {
    compile_candidates_with_commands(domain, maximum_points, usize::MAX)
}

/// When a prefix uses more pending records than Core has room for, no
/// descendant in the group is admissible. All remaining slot costs are
/// nonnegative. Keep costs zero, Cancel/Post/Amend cost one and either form
/// of replacement costs two, including the command waiting for an ack.
pub(crate) fn compile_candidates_with_commands(
    domain: &super::action_domain::Domain,
    maximum_points: usize,
    command_headroom: usize,
) -> Result<Vec<Candidate>> {
    let cost = |mode| match mode {
        0 => 0,
        3 | 4 => 2,
        _ => 1,
    };
    domain.axes()?;
    if maximum_points == 0 {
        return Err("missing candidate compilation capacity".into());
    }
    let ceil = |n: i128, d: i128| n / d + i128::from(n % d != 0);
    let rules = &domain.rules;
    let tick = i128::from(rules.units.tick);
    let lot = i128::from(rules.units.lot);
    let mut choices = Vec::new();
    choices
        .try_reserve_exact(domain.slots.len())
        .map_err(|_| "action choices allocation failed")?;
    for slot in &domain.slots {
        // Keep and Cancel do not depend on price or quantity. Enumerate each
        // once, retaining every legal tick/lot for the other command kinds.
        let mut points = vec![[0, slot.minimum_price_tick, 0]];
        if slot.existing.is_some() && command_headroom >= 1 {
            points.push([1, slot.minimum_price_tick, 0]);
        }
        if points.len() > maximum_points {
            return Err("candidate compilation capacity exceeded".into());
        }
        let maximum_lots = slot.maximum_lots.min(rules.max_quantity / rules.units.lot);
        let minimum_lots = ceil(i128::from(rules.min_quantity), lot);
        if command_headroom >= 1 && maximum_lots > 0 && i128::from(maximum_lots) >= minimum_lots {
            let maximum_quantity = lot * i128::from(maximum_lots);
            // Below this exact notional threshold no quantity in the slot
            // can pass the venue rules. Avoid scanning arbitrarily many
            // rejected integer points before reaching the legal interval.
            let minimum_price = i128::from(slot.minimum_price_tick)
                .max(ceil(i128::from(rules.min_price), tick))
                .max(ceil(
                    rules.min_notional_product_atoms,
                    tick * maximum_quantity,
                ));
            let maximum_price = i128::from(slot.maximum_price_tick)
                .min(i128::from(i64::MAX) / tick)
                .min(if rules.max_price == 0 {
                    i128::from(i64::MAX)
                } else {
                    i128::from(rules.max_price) / tick
                });
            if minimum_price <= maximum_price {
                let first = i64::try_from(minimum_price).map_err(|_| "price tick overflow")?;
                let last = i64::try_from(maximum_price).map_err(|_| "price tick overflow")?;
                let modes: &[i64] = match (slot.existing.is_some(), command_headroom >= 2) {
                    (true, true) => &[2, 3, 4],
                    (true, false) => &[2],
                    (false, _) => &[1],
                };
                for price in first..=last {
                    let atoms = price
                        .checked_mul(rules.units.tick)
                        .ok_or("price conversion overflow")?;
                    let Some((minimum, maximum)) = rules.quantity_domain(atoms, false)? else {
                        return Err("legal action price interval lost quantity support".into());
                    };
                    let maximum = maximum.min(maximum_lots);
                    if minimum > maximum {
                        return Err("legal action quantity interval is empty".into());
                    }
                    let width = usize::try_from(i128::from(maximum) - i128::from(minimum) + 1)
                        .map_err(|_| "integer action cardinality overflow")?;
                    let next = width
                        .checked_mul(modes.len())
                        .and_then(|n| n.checked_add(points.len()))
                        .ok_or("integer action cardinality overflow")?;
                    if next > maximum_points {
                        return Err("candidate compilation capacity exceeded".into());
                    }
                    points
                        .try_reserve(next - points.len())
                        .map_err(|_| "action choices allocation failed")?;
                    for lots in minimum..=maximum {
                        for mode in modes {
                            points.push([*mode, price, lots]);
                        }
                    }
                }
            }
        }
        // Preserve the prior mixed-radix first-occurrence order, with the
        // irrelevant Keep/Cancel aliases removed.
        points.sort_by_key(|point| (point[2], point[1], point[0]));
        choices.push(points);
    }
    // Group canonical points by the slots already fixed. Iterate with a heap
    // stack so the number of slots does not use the call stack. Visit the
    // slowest mixed-radix axis first to preserve candidate ordering.
    let count = choices.len();
    let mut point = vec![0; count * 3];
    let mut path = Vec::new();
    path.try_reserve_exact(
        count
            .checked_add(1)
            .ok_or("action path cardinality overflow")?,
    )
    .map_err(|_| "action path allocation failed")?;
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    path.push((0_usize, command_headroom));
    while let Some((next, available)) = path.pop() {
        let depth = path.len();
        if depth < count {
            let slot = count - depth - 1;
            // Choices are sorted by (lots, price, mode), so cost is not
            // necessarily monotone. With no room even the first costly
            // choice can be skipped together with all later ones.
            let choice = if available == 0 && next > 0 {
                None
            } else {
                choices[slot]
                    .iter()
                    .enumerate()
                    .skip(next)
                    .find(|(_, p)| cost(p[0]) <= available)
            };
            if let Some((index, selected)) = choice {
                point[slot * 3..slot * 3 + 3].copy_from_slice(selected);
                path.push((index + 1, available));
                path.push((0, available - cost(selected[0])));
            }
            continue;
        }
        if candidates.len() == maximum_points {
            return Err("candidate compilation capacity exceeded".into());
        }
        let plan = domain
            .compile(&point)?
            .ok_or("normalized legal candidate failed compilation")?;
        let id = fingerprint(&plan)?;
        if !seen.insert(id.clone()) {
            return Err("normalized action points have duplicate command identities".into());
        }
        candidates
            .try_reserve(1)
            .map_err(|_| "action candidate allocation failed")?;
        candidates.push(Candidate { id, plan });
    }
    Ok(candidates)
}

#[cfg(test)]
mod candidate_invariants {
    use super::*;
    use crate::joint::{
        action_domain::{Domain, Slot},
        control::Action,
        market::OrderKey,
    };

    fn domain() -> Domain {
        Domain {
            rules: crate::rules::LimitRules {
                symbol: "FIXED".into(),
                version: 1,
                units: crate::rules::Units {
                    price_decimals: 0,
                    quantity_decimals: 0,
                    tick: 1,
                    lot: 1,
                },
                min_price: 1,
                max_price: 0,
                min_quantity: 1,
                max_quantity: 2,
                min_notional_product_atoms: 0,
            },
            command_id_start: 10,
            slots: vec![
                Slot {
                    side: 1,
                    existing: Some(OrderKey {
                        id: 1,
                        generation: 0,
                    }),
                    replacement_id: 2,
                    minimum_price_tick: 100,
                    maximum_price_tick: 101,
                    maximum_lots: 2,
                },
                Slot {
                    side: -1,
                    existing: None,
                    replacement_id: 3,
                    minimum_price_tick: 102,
                    maximum_price_tick: 103,
                    maximum_lots: 2,
                },
            ],
        }
    }

    #[test]
    fn all_layer_price_quantity_and_management_combinations_fit_actual_capacity() {
        let domain = domain();
        // Existing slot: Keep + Cancel + 3 management kinds * 2 prices * 2 lots.
        // Empty slot: Keep + 2 prices * 2 lots. Exactly 14 * 5 distinct plans.
        let candidates = compile_candidates(&domain, 70).unwrap();
        assert_eq!(candidates.len(), 70);
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c.plan.commands.is_empty())
                .count(),
            1
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c
                    .plan
                    .commands
                    .iter()
                    .any(|cmd| matches!(cmd.action, Action::Amend { .. })))
                .count(),
            20
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c.plan.commands.iter().any(|cmd| cmd.after_ack == vec![10]))
                .count(),
            20
        );
        for bid in 100..=101 {
            for bid_lots in 1..=2 {
                for ask in 102..=103 {
                    for ask_lots in 1..=2 {
                        assert!(candidates.iter().any(|c| c.plan.commands.len() == 2
                            && matches!(c.plan.commands[0].action, Action::Amend { price, total_lots, .. }
                                if price == bid && total_lots == bid_lots)
                            && matches!(c.plan.commands[1].action, Action::Post { price, lots, .. }
                                if price == ask && lots == ask_lots)));
                    }
                }
            }
        }
        assert_eq!(
            candidates.iter().map(|c| &c.id).collect::<Vec<_>>(),
            compile_candidates(&domain, 70)
                .unwrap()
                .iter()
                .map(|c| &c.id)
                .collect::<Vec<_>>()
        );
        assert!(
            compile_candidates(&domain, 69)
                .unwrap_err()
                .contains("capacity")
        );
    }

    #[test]
    fn exact_venue_intervals_skip_illegal_aliases_without_losing_legal_lots() {
        let mut domain = domain();
        domain.slots.remove(0);
        domain.slots[0].minimum_price_tick = 1;
        domain.slots[0].maximum_price_tick = 3;
        domain.slots[0].maximum_lots = 3;
        domain.rules.max_quantity = 3;
        domain.rules.min_notional_product_atoms = 6;
        let candidates = compile_candidates(&domain, 4).unwrap();
        let mut posts = candidates
            .iter()
            .flat_map(|c| &c.plan.commands)
            .map(|c| match c.action {
                Action::Post { price, lots, .. } => (price, lots),
                _ => panic!("unexpected fixed-domain command"),
            })
            .collect::<Vec<_>>();
        posts.sort_unstable();
        assert_eq!(posts, vec![(2, 3), (3, 2), (3, 3)]);
        assert_eq!(candidates.len(), 4);
        assert!(
            compile_candidates(&domain, 3)
                .unwrap_err()
                .contains("capacity")
        );

        // A huge declared box with no venue-valid quote still has one Keep.
        domain.slots[0].maximum_price_tick = i64::MAX;
        domain.slots[0].maximum_lots = i64::MAX;
        domain.rules.max_price = 1;
        assert_eq!(compile_candidates(&domain, 1).unwrap().len(), 1);
    }
}
