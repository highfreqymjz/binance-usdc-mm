//! Offline exact-integer enumeration for a bounded passive grammar. This
//! produces a Core feasibility report, not a joint action law or a release
//! mutation; online control uses bound kernel transitions directly.
use crate::{
    Result,
    engine::{CommandStatus, State},
    joint::{action_domain::Domain, control::Plan},
};
use serde::{Deserialize, Serialize};
/// Current-state construction, as opposed to user-supplied candidate offsets.
/// This is exhaustive for the bounded independent passive slot grammar only;
/// it is not a certificate for the complete semi-Markov control domain.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoritativeDomain {
    pub domain: Domain,
    pub state_hash: String,
    pub now_ns: u64,
    pub expires_ns: u64,
    pub coverage_omissions: Vec<String>,
}

fn action_state_hash(state: &State, now_ns: u64, expires_ns: u64) -> Result<String> {
    crate::joint::controller::fingerprint(&(
        state.sequence,
        &state.config,
        &state.orders,
        &state.commands,
        &state.book,
        &state.ledger,
        &state.health,
        &state.official_mark,
        now_ns,
        expires_ns,
    ))
}

/// Derive every price tick and venue quantity for each extant order and every
/// possible new passive order slot. Resource/FSM constraints are checked by
/// Core preview on the joint plan; they must not be approximated per order.
/// An allocation or enumeration ceiling is a failure, never a truncation.
pub fn authoritative_domain(
    state: &State,
    now_ns: u64,
    expires_ns: u64,
    maximum_slots: usize,
) -> Result<AuthoritativeDomain> {
    use crate::joint::{action_domain::Slot, market::OrderKey};
    let rules = &state.config.contract.limits;
    rules.validate()?;
    state.config.mandate.validate()?;
    if expires_ns <= now_ns || maximum_slots == 0 {
        return Err("invalid authoritative action window or slot capacity".into());
    }
    let quote_authorized = state.config.mandate.complete().is_ok()
        && state
            .config
            .mandate
            .expires_ns
            .is_some_and(|t| now_ns < t && expires_ns <= t);
    let sides: Vec<i8> = [1i8, -1]
        .into_iter()
        .filter(|side| quote_authorized && state.config.mandate.allows_side(i64::from(*side)))
        .collect();
    let active: Vec<_> = state
        .orders
        .iter()
        .filter(|(_, o)| !o.order.terminal)
        .collect();
    // All maximum_orders new slots are necessary even when orders exist:
    // cancellation can release capacity. Exact preview handles concurrency.
    let new_slots = state
        .config
        .maximum_orders
        .checked_mul(sides.len())
        .ok_or("authoritative slot cardinality overflow")?;
    let slot_count = active
        .len()
        .checked_add(new_slots)
        .ok_or("authoritative slot cardinality overflow")?;
    if slot_count > maximum_slots {
        return Err("authoritative action slot capacity exceeded; domain not truncated".into());
    }
    let quote_bounds = |side: i8, existing: bool| -> Result<(i64, i64, i64)> {
        if !sides.contains(&side) {
            return Ok((1, 1, 0)); // only Keep/Cancel remain representable
        }
        if state.book.invalid.is_some() {
            return Err("authoritative passive domain needs a valid canonical book".into());
        }
        let bid = *state
            .book
            .bids
            .keys()
            .next_back()
            .ok_or("missing canonical bid")?;
        let ask = *state
            .book
            .asks
            .keys()
            .next()
            .ok_or("missing canonical ask")?;
        if bid <= 0 || ask <= bid {
            return Err("invalid canonical passive price bounds".into());
        }
        let tick = rules.units.tick;
        let lower = (rules.min_price / tick + i64::from(rules.min_price % tick != 0)).max(1);
        let venue_upper = if rules.max_price > 0 {
            Some(rules.max_price / tick)
        } else {
            None
        };
        let (lower, upper) = if side == 1 {
            (
                lower,
                venue_upper.unwrap_or(i64::MAX / tick).min((ask - 1) / tick),
            )
        } else {
            let upper =
                venue_upper.ok_or("unbounded ask price: no proven finite lawful action cover")?;
            (
                lower.max(
                    (bid / tick)
                        .checked_add(1)
                        .ok_or("passive price overflow")?,
                ),
                upper,
            )
        };
        if upper < lower {
            return Ok((1, 1, 0));
        }
        // Amendments specify total order quantity, so retain their venue
        // bound and let the joint preview account for already-filled lots.
        // A new order is bounded by live reconciled capital and margin tiers.
        let maximum_lots = if existing {
            rules.max_quantity / rules.units.lot
        } else {
            state.maximum_post_lots(side, upper * rules.units.tick, now_ns)?
        };
        Ok((lower, upper, maximum_lots))
    };
    let mut next_order = state
        .orders
        .keys()
        .copied()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("order identity exhausted")?;
    next_order = next_order.max(
        state
            .commands
            .keys()
            .copied()
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("order identity exhausted")?,
    );
    // Include posted/replacement identities reserved by waiting intents too.
    for intent in state.commands.values() {
        use crate::joint::control::Action;
        let id = match &intent.command.action {
            Action::Post { key, .. } => Some(key.id),
            _ => None,
        };
        if let Some(id) = id {
            next_order = next_order.max(id.checked_add(1).ok_or("order identity exhausted")?);
        }
    }
    let command_id_start = state
        .commands
        .keys()
        .copied()
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("command identity exhausted")?;
    command_id_start
        .checked_add(
            u64::try_from(slot_count)
                .map_err(|_| "slot count overflow")?
                .checked_mul(2)
                .ok_or("command identity overflow")?,
        )
        .ok_or("command identity exhausted")?;
    let mut slots = Vec::new();
    slots
        .try_reserve_exact(slot_count)
        .map_err(|_| "action slot allocation failed")?;
    for item in active
        .iter()
        .map(|(id, o)| -> Result<(i8, Option<OrderKey>)> {
            Ok((
                i8::try_from(o.order.side).map_err(|_| "invalid order side")?,
                Some(OrderKey {
                    id: **id,
                    generation: o.generation,
                }),
            ))
        })
        .chain(
            sides
                .iter()
                .flat_map(|side| (0..state.config.maximum_orders).map(move |_| Ok((*side, None)))),
        )
    {
        let (side, existing) = item?;
        let (minimum_price_tick, maximum_price_tick, maximum_lots) =
            quote_bounds(side, existing.is_some())?;
        slots.push(Slot {
            side,
            existing,
            replacement_id: next_order,
            minimum_price_tick,
            maximum_price_tick,
            maximum_lots,
        });
        next_order = next_order
            .checked_add(1)
            .ok_or("order identity exhausted")?;
    }
    let domain = Domain {
        rules: rules.clone(),
        command_id_start,
        slots,
    };
    domain.axes()?;
    Ok(AuthoritativeDomain {
        domain, state_hash: action_state_hash(state, now_ns, expires_ns)?, now_ns, expires_ns,
        coverage_omissions: vec![
            "protective reduce actions are outside the passive slot grammar".into(),
            "cross-slot acknowledgement dependencies and command order permutations are not enumerated".into(),
            "side-changing replacements are not represented by a single slot".into(),
            "multiple future waves of new orders and future-book contingent prices are outside the snapshot grammar".into(),
            "Core preview rejection may reflect unavailable model support, not physical illegality".into(),
        ],
    })
}

fn validate_authoritative_domain(state: &State, domain: &AuthoritativeDomain) -> Result<()> {
    let expected = authoritative_domain(
        state,
        domain.now_ns,
        domain.expires_ns,
        domain.domain.slots.len().max(1),
    )?;
    if crate::joint::controller::fingerprint(&expected)?
        != crate::joint::controller::fingerprint(domain)?
    {
        return Err("authoritative action domain or state changed".into());
    }
    Ok(())
}

pub fn compile_authoritative(
    state: &State,
    domain: &AuthoritativeDomain,
    maximum_points: usize,
) -> Result<DomainReport> {
    validate_authoritative_domain(state, domain)?;
    let mut report = compile(
        state,
        &domain.domain,
        domain.now_ns,
        domain.expires_ns,
        maximum_points,
    )?;
    report.coverage_omissions = domain.coverage_omissions.clone();
    report.scope_hash = crate::joint::controller::fingerprint(domain)?;
    Ok(report)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub plan: Plan,
    pub resulting_mode_signature: String,
    pub prepared_commands: usize,
    pub waiting_commands: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainReport {
    pub core_sequence: u64,
    pub rules_version: u64,
    pub candidates: Vec<Candidate>,
    /// Canonical integer points compiled after exact venue and pending-command filtering.
    /// Keep/Cancel each count once, independent of irrelevant price/lot axes.
    pub visited_integer_points: usize,
    pub rejected: Vec<(String, String)>,
    pub scope_hash: String,
    /// Nonempty means no full action-domain or zero candidate-exterior error claim.
    pub coverage_omissions: Vec<String>,
}
pub fn compile(
    state: &State,
    domain: &Domain,
    now_ns: u64,
    expires_ns: u64,
    maximum_points: usize,
) -> Result<DomainReport> {
    if domain.rules.version != state.config.contract.identity.rules_version
        || domain.rules.symbol != state.config.contract.identity.instrument
        || super::joint::controller::fingerprint(&domain.rules)?
            != super::joint::controller::fingerprint(&state.config.contract.limits)?
    {
        return Err("candidate domain uses stale or foreign contract rules".into());
    }
    let candidates = super::joint::controller::compile_candidates_with_commands(
        domain, maximum_points, state.pending_command_headroom()?,
    )?;
    let mut result = DomainReport {
        core_sequence: state.sequence,
        rules_version: domain.rules.version,
        candidates: Vec::new(),
        visited_integer_points: candidates.len(),
        rejected: Vec::new(),
        scope_hash: super::joint::controller::fingerprint(domain)?,
        coverage_omissions: vec![
            "configured candidate bounds are not an authoritative full action cover".into(),
        ],
    };
    for candidate in candidates {
        match state.preview_plan(&candidate.plan, now_ns, expires_ns) {
            Ok(next) => {
                let prepared_commands = candidate
                    .plan
                    .commands
                    .iter()
                    .filter(|c| {
                        next.commands
                            .get(&c.id)
                            .is_some_and(|i| i.status == CommandStatus::Prepared)
                    })
                    .count();
                let waiting_commands = candidate
                    .plan
                    .commands
                    .iter()
                    .filter(|c| {
                        next.commands
                            .get(&c.id)
                            .is_some_and(|i| i.status == CommandStatus::Waiting)
                    })
                    .count();
                result.candidates.push(Candidate {
                    id: candidate.id,
                    plan: candidate.plan,
                    resulting_mode_signature: super::joint::qvi_runtime::mode_signature(&next)?,
                    prepared_commands,
                    waiting_commands,
                });
            }
            Err(reason) => result.rejected.push((candidate.id, reason)),
        }
    }
    Ok(result)
}
