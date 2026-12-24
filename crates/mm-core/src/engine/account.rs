//! Only facts and outstanding obligations cross process boundaries.
use super::*;

type Services = imbl::OrdMap<u64, crate::service::Record>;
type Terminals = imbl::OrdMap<u64, TerminalReport>;
type Settled = crate::ledger::cold::Index<u64, TerminalReport>;
type Cached<T> = Option<(T, Arc<[u8]>)>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Account<
    C = imbl::OrdMap<u64, Intent>,
    L = Ledger,
    O = imbl::OrdMap<u64, ManagedOrder>,
    F = Arc<Config>,
    S = Services,
    T = Terminals,
    A = Settled,
> {
    config: F,
    config_ready: bool,
    handback: Option<crate::control::model::Watermark>,
    service_stop: Option<ServiceStop>,
    previous_service_stop: Option<ServiceStop>,
    service_identity: Option<ServiceIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_source_commit: Option<String>,
    private_cursors: imbl::OrdMap<String, (u64, String)>,
    source_epochs: BTreeMap<String, u64>,
    funding_history: Option<crate::facts::FundingHistory>,
    last_service_id: u64,
    services: S,
    adapter_binding: Option<String>,
    ledger: L,
    orders: O,
    terminal_reports: T,
    settled_reports: A,
    commands: C,
    identity_watermarks: IdentityWatermarks,
    protective_cancel_ttl_ns: Option<u64>,
    consumed_loss: i128,
    renewal_generation: u64,
    emergency_reason: Option<String>,
    venue_sweep: VenueSweep,
    halted: BTreeSet<String>,
    sequence: u64,
    clock_ns: u64,
    recovery: Option<crate::recovery::Report>,
    handback_sequence: Option<u64>,
    operating_opening: Option<OperatingOpening>,
    operating_ledger: crate::operating_ledger::OperatingLedger,
    transport_evidence: imbl::OrdMap<u64, String>,
    requests: crate::request_budget::ManagedRequests,
    reduce_halts: BTreeSet<String>,
    last_reduce_refusal: Option<(i64, u64, Action)>,
}

impl State {
    /// Whether a command is an obligation or a fact a later process needs.
    ///
    /// A command stays durable while it is unresolved, while its order can
    /// still change (not terminal, a command of it pending, or its terminal
    /// report not yet settled), and, for a reduction, while its order is
    /// known at all: `venue_order_price` reads the reduction of a reduce-only
    /// order whenever the venue lists it. TerminalUnknown also survives:
    /// the archive cannot name the generation that won the race.
    /// Every other resolved command is
    /// read only inside the run that issued it (the learner from its warm-up
    /// origin, the decision's sibling checks, diagnostics) and stays in
    /// memory for that run. A new process never reads it: its learner starts
    /// at its own origin, unsent commands do not survive a restart, and
    /// `identity_watermarks` refuses a reused id.
    fn durable_command(&self, intent: &Intent) -> bool {
        if matches!(
            intent.status,
            CommandStatus::Waiting
                | CommandStatus::Prepared
                | CommandStatus::Attempted
                | CommandStatus::Unknown
                | CommandStatus::TerminalUnknown
        ) {
            return true;
        }
        let order_id = Self::command_order_id(&intent.command);
        let Some(managed) = self.orders.get(&order_id) else {
            return false;
        };
        matches!(intent.command.action, Action::Reduce { .. })
            || !managed.order.terminal
            || managed.order.pending != Pending::None
            || self.terminal_reports.contains_key(&order_id)
            || self.pending_commands_for_order(order_id).next().is_some()
    }
}

// A single writer-local entry. Holding the persistent maps forces
// copy-on-write for any later mutation, including status and receipts.
// Only typed, finite-checked values produced here supply raw JSON.
// The typed recovery decoder is unchanged: it reads the commands present.
#[derive(Default)]
pub(super) struct CommandEncoding {
    last: Option<Encoded>,
    ledger: crate::ledger::LedgerEncoding,
    orders: Cached<imbl::OrdMap<u64, ManagedOrder>>,
    config: Cached<Arc<Config>>,
    services: Cached<Services>,
    terminals: Cached<Terminals>,
    settled: crate::ledger::cold::ArchiveEncoding,
    periods: Cached<imbl::Vector<Arc<crate::operating_ledger::ClosedPeriod>>>,
    sealed: Cached<crate::operating_ledger::BookingArchive>,
    bookings: Cached<imbl::OrdMap<u64, crate::operating_ledger::BookingBatch>>,
}

struct Encoded {
    commands: imbl::OrdMap<u64, Intent>,
    orders: imbl::OrdMap<u64, ManagedOrder>,
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    durable: BTreeMap<u64, Arc<serde_json::value::RawValue>>,
}

// Reuse only an exact typed match. Keep one immutable generation per
// component, so memory usage does not grow with the number of snapshots.
fn component<T: Serialize + Clone>(
    slot: &mut Cached<T>,
    value: &T,
    equal: impl FnOnce(&T, &T) -> bool,
) -> Result<Arc<[u8]>> {
    if !slot.as_ref().is_some_and(|(v, _)| equal(v, value)) {
        crate::finite::check(value)?;
        *slot = Some((
            value.clone(),
            serde_json::to_vec(value).map_err(crate::journal::err)?.into(),
        ));
    }
    slot.as_ref()
        .map(|(_, json)| Arc::clone(json))
        .ok_or_else(|| "missing account component".into())
}

impl CommandEncoding {
    /// The durable commands of `s` as JSON, and their ids.
    fn refresh(&mut self, s: &State) -> Result<()> {
        if !self.last.as_ref().is_some_and(|old| {
            old.commands.ptr_eq(&s.commands)
                && old.orders.ptr_eq(&s.orders)
                && old.terminal_reports.ptr_eq(&s.terminal_reports)
        }) {
            // Eligibility depends on order settlement as well as command status.
            // Recompute membership, but encode only changed durable intents.
            let mut durable = BTreeMap::new();
            for (&id, intent) in &s.commands {
                if !s.durable_command(intent) { continue; }
                let unchanged = self.last.as_ref().and_then(|old| {
                    let previous = old.commands.get(&id)?;
                    if std::ptr::eq(previous, intent) || previous == intent {
                        old.durable.get(&id)
                    } else { None }
                });
                let raw = match unchanged {
                    Some(bytes) => Arc::clone(bytes),
                    None => {
                        crate::finite::check(intent)?;
                        Arc::from(serde_json::value::to_raw_value(intent).map_err(crate::journal::err)?)
                    }
                };
                durable.insert(id, raw);
            }
            self.last = Some(Encoded {
                commands: s.commands.clone(),
                orders: s.orders.clone(),
                terminal_reports: s.terminal_reports.clone(),
                durable,
            });
        }
        Ok(())
    }
}

pub(super) fn encode(
    s: &State,
    cache: &mut CommandEncoding,
    handback: Option<&crate::control::model::Watermark>,
) -> Result<crate::journal::Body> {
    cache.refresh(s)?;
    let ledger = cache.ledger.encode(&s.ledger)?;
    let orders = component(&mut cache.orders, &s.orders, |a, b| a.ptr_eq(b))?;
    let config = component(&mut cache.config, &s.config, Arc::ptr_eq)?;
    let encoded = cache.last.as_ref().ok_or("missing command encoding")?;
    let commands = &encoded.durable;
    let account = Account {
        config,
        config_ready: s.config.requests.budget.ready,
        handback: handback.cloned(),
        service_stop: s.service_stop.clone(),
        previous_service_stop: s.previous_service_stop.clone(),
        service_identity: s.service_identity.clone(),
        previous_source_commit: s.previous_source_commit.clone(),
        private_cursors: s
            .source_sequences
            .iter()
            .filter(|(key, _)| key.starts_with("private/") || key.starts_with("recovery/"))
            .map(|(key, v)| (key.clone(), v.clone()))
            .collect(),
        source_epochs: s
            .source_epochs
            .iter()
            .filter(|(key, _)| key.starts_with("private/") || key.starts_with("recovery/"))
            .map(|(key, v)| (key.clone(), *v))
            .collect(),
        funding_history: s.funding_history.clone(),
        last_service_id: s.last_service_id,
        services: component(&mut cache.services, &s.services, |a, b| a.ptr_eq(b))?,
        adapter_binding: s.adapter_binding.clone(),
        ledger,
        orders,
        terminal_reports: component(&mut cache.terminals, &s.terminal_reports, |a, b| a.ptr_eq(b))?,
        // The archive compares count and authenticated root. An unchanged
        // index requires no cold segment reads to publish the next account.
        settled_reports: cache.settled.encode(&s.settled_reports)?,
        commands,
        identity_watermarks: s.identity_watermarks,
        protective_cancel_ttl_ns: s.protective_cancel_ttl_ns,
        consumed_loss: s.safety.consumed_loss,
        renewal_generation: s.safety.renewal_generation,
        emergency_reason: s.safety.emergency_reason.clone(),
        venue_sweep: if s.service_stop.is_some() {
            s.venue_sweep.clone()
        } else {
            Default::default()
        },
        halted: s.halted.clone(),
        sequence: s.sequence,
        clock_ns: s.clock_ns,
        recovery: s.service_stop.as_ref().and_then(|_| s.recovery.clone()),
        handback_sequence: s.handback_sequence,
        operating_opening: s.operating_opening.clone(),
        operating_ledger: s.operating_ledger.clone(),
        // Read only for the command it belongs to (`TransportResponse`).
        transport_evidence: s
            .transport_evidence
            .iter()
            .filter(|(id, _)| commands.contains_key(*id))
            .map(|(&id, evidence)| (id, evidence.clone()))
            .collect(),
        requests: s.requests.clone(),
        reduce_halts: s.reduce_halts.clone(),
        last_reduce_refusal: s.last_reduce_refusal.clone(),
    };
    // Exhaustive destructuring keeps the durable field list in lockstep
    // with recovery. Cached components already contain checked JSON.
    macro_rules! sections {
        ($($name:ident),+ $(,)?) => {{
            let Account { $($name),+ } = account;
            let mut parts = Vec::new();
            let mut buf = vec![b'{'];
            macro_rules! emit {
                (operating_ledger, $value:expr) => {{
                    // Independent sections keep a change to the live counters from
                    // reading or rewriting any sealed booking blocks.
                    let crate::operating_ledger::OperatingLedger {
                        previous, sealed_bookings, bookings, first_unprojected_sequence,
                        closing, capital_atom_ns, observed_drawdown, decisions,
                        decisions_with_plan, attempted, attempted_count,
                    } = $value;
                    buf.extend_from_slice(br#"{"previous":"#);
                    shared(&mut parts, &mut buf, component(&mut cache.periods, &previous,
                        |a,b| a.ptr_eq(b) || (a.len() == b.len()
                            && a.iter().zip(b).all(|(x,y)| Arc::ptr_eq(x,y))))?);
                    if !sealed_bookings.is_empty() {
                        buf.extend_from_slice(br#","sealed_bookings":"#);
                    }
                    // Always retain the same section indexes, even on first seal.
                    let archive = component(&mut cache.sealed, &sealed_bookings,
                        crate::operating_ledger::BookingArchive::same_blocks)?;
                    shared(&mut parts, &mut buf, if sealed_bookings.is_empty() {
                        Arc::from(&[][..])
                    } else { archive });
                    buf.extend_from_slice(br#","bookings":"#);
                    shared(&mut parts, &mut buf, component(&mut cache.bookings, &bookings,
                        |a,b| a.ptr_eq(b))?);
                    macro_rules! field {
                        ($v:ident) => {{
                            buf.extend_from_slice(concat!(",\"", stringify!($v), "\":").as_bytes());
                            crate::finite::check(&$v)?;
                            serde_json::to_writer(&mut buf, &$v).map_err(crate::journal::err)?;
                        }};
                    }
                    field!(first_unprojected_sequence);
                    field!(closing);
                    field!(capital_atom_ns);
                    if observed_drawdown.is_some() { field!(observed_drawdown); }
                    field!(decisions);
                    field!(decisions_with_plan);
                    field!(attempted);
                    if attempted_count.is_some() { field!(attempted_count); }
                    buf.push(b'}');
                    parts.push(std::mem::take(&mut buf).into());
                }};
                (config, $value:expr) => { shared(&mut parts, &mut buf, $value) };
                (services, $value:expr) => { shared(&mut parts, &mut buf, $value) };
                (ledger, $value:expr) => {{ parts.push(std::mem::take(&mut buf).into()); parts.extend($value); }};
                (orders, $value:expr) => { shared(&mut parts, &mut buf, $value) };
                (terminal_reports, $value:expr) => { shared(&mut parts, &mut buf, $value) };
                (settled_reports, $value:expr) => { shared(&mut parts, &mut buf, $value) };
                ($field:ident, $value:expr) => {{
                    crate::finite::check(&$value)?;
                    serde_json::to_writer(&mut buf, &$value).map_err(crate::journal::err)?;
                    parts.push(std::mem::take(&mut buf).into());
                }};
            }
            $(
                buf.extend_from_slice(concat!('"', stringify!($name), "\":").as_bytes());
                emit!($name, $name);
                buf.push(b',');
            )+
            buf[0] = b'}';
            parts.push(buf.into());
            crate::journal::Body(parts)
        }};
    }
    fn shared(parts: &mut Vec<Arc<[u8]>>, buf: &mut Vec<u8>, value: Arc<[u8]>) {
        parts.push(std::mem::take(buf).into());
        parts.push(value);
    }
    Ok(sections!(
        config, config_ready, handback, service_stop, previous_service_stop, service_identity,
        previous_source_commit, private_cursors, source_epochs, funding_history,
        last_service_id, services, adapter_binding, ledger, orders, terminal_reports,
        settled_reports, commands, identity_watermarks, protective_cancel_ttl_ns,
        consumed_loss, renewal_generation, emergency_reason, venue_sweep, halted, sequence,
        clock_ns, recovery, handback_sequence, operating_opening, operating_ledger,
        transport_evidence, requests, reduce_halts, last_reduce_refusal
    ))
}

pub(super) fn open(
    bytes: &[u8],
    sequence: u64,
    hash: [u8; 32],
) -> Result<(State, Option<crate::control::model::Watermark>)> {
    let mut a: Account = serde_json::from_slice(bytes).map_err(crate::journal::err)?;
    Arc::make_mut(&mut a.config).requests.budget.ready = a.config_ready;
    let mut state = State::new((*a.config).clone())?;
    state.config = a.config;
    state.service_stop = a.service_stop;
    state.previous_service_stop = a.previous_service_stop;
    state.service_identity = a.service_identity;
    state.previous_source_commit = a.previous_source_commit;
    state.source_epochs = a.source_epochs.into();
    state.source_sequences = a.private_cursors;
    state.funding_history = a.funding_history;
    state.last_service_id = a.last_service_id;
    state.services = a.services;
    state.adapter_binding = a.adapter_binding;
    state.ledger = a.ledger;
    state.orders = a.orders;
    state.terminal_reports = a.terminal_reports;
    state.settled_reports = a.settled_reports;
    state.commands = a.commands;
    state.identity_watermarks = a.identity_watermarks;
    state.protective_cancel_ttl_ns = a.protective_cancel_ttl_ns;
    if a.consumed_loss < 0 {
        return Err("negative consumed loss".into());
    }
    state.safety.consumed_loss = a.consumed_loss;
    state.safety.renewal_generation = a.renewal_generation;
    state.safety.emergency_reason = a.emergency_reason;
    state.venue_sweep = a.venue_sweep;
    state.halted = a.halted;
    state.sequence = a.sequence;
    state.clock_ns = a.clock_ns;
    state.recovery = a.recovery;
    // The marker may already have been consumed before a crash. The
    // surviving authorization still needs its matching durable proof.
    match (a.handback_sequence, a.handback.as_ref()) {
        (None, None) => {}
        (Some(cut), Some(proof)) if cut == proof.sequence && cut < sequence
            && state.halted.contains(WATCHDOG_TAKEOVER_HALT) => proof.validate()?,
        _ => return Err("inconsistent recovered watchdog handback".into()),
    }
    state.handback_sequence = a.handback_sequence;
    state.operating_opening = a.operating_opening;
    state.operating_ledger = a.operating_ledger;
    state.transport_evidence = a.transport_evidence;
    state.requests = a.requests;
    state.reduce_halts = a.reduce_halts;
    state.last_reduce_refusal = a.last_reduce_refusal;
    state.order_indexes = OnceLock::new();
    state.own_displayed = OnceLock::new();
    state.unsettled_terminal_ids = OnceLock::new();
    state.pending_command_index = OnceLock::new();
    // The generation index stores the embedded command id and uses it
    // to index the durable map. Reject inconsistent identities before
    // rebuilding it. Compaction may leave gaps below either frontier.
    if state.orders.keys().next_back().is_some_and(|&id| id > state.identity_watermarks.order)
        || state.commands.iter().any(|(&id, intent)| {
            id != intent.command.id || id > state.identity_watermarks.command
                || State::command_order_id(&intent.command) > state.identity_watermarks.order
                || intent.receipt.as_ref().is_some_and(|receipt| receipt.command_id != id)
        })
    {
        return Err("recovered order or command conflicts with durable identity allocation".into());
    }
    // BeginSession converts both sides of the attempt to Unknown. Check
    // their correspondence before that transition can hide a split state.
    for (&id, intent) in &state.commands {
        use crate::request_budget::AttemptState;
        let expected = match intent.status {
            CommandStatus::Attempted => AttemptState::Attempted,
            CommandStatus::Unknown => AttemptState::Unknown,
            CommandStatus::TerminalUnknown => {
                // Resolved reservations may already have aged out. The
                // native order must still prove exhaustion of its final total.
                let order_id = State::command_order_id(&intent.command);
                let managed = state.orders.get(&order_id).ok_or("missing exhausted order")?;
                let units = state.config.contract.units();
                // ContractChanged preserves atom scales, but may replace
                // tick and lot. Never reprice a settled historical amendment
                // with a later rule set. Its positive integral steps must
                // still be recoverable from the unchanged native amounts.
                let rules = state.config.contract.identity.rules_version;
                let matches_atoms = |count: i64, step: i64, atoms: i64| {
                    count > 0 && atoms > 0 && if intent.rule_version == rules {
                        count.checked_mul(step) == Some(atoms)
                    } else {
                        intent.rule_version < rules && atoms % count == 0
                    }
                };
                let evidence = intent.resolved_evidence.as_deref().ok_or("missing exhaustion proof")?;
                let identical = evidence.strip_prefix("exhausted:").is_some_and(crate::control::model::is_sha256);
                let proven_atoms = |prefix: &str| evidence.strip_prefix(prefix)
                    .and_then(|e| e.split_once(':'))
                    .filter(|(_, hash)| crate::control::model::is_sha256(hash))
                    .and_then(|(n, _)| n.parse::<i64>().ok());
                let reduced_atoms = proven_atoms("exhausted-before-shrink:");
                let repriced_atoms = proven_atoms("exhausted-before-reprice:");
                let key = match &intent.command.action {
                    Action::Amend { key, new_generation, price, total_lots }
                        if *new_generation > key.generation
                            && ((identical && matches_atoms(*total_lots, units.lot, managed.order.total)
                                && matches_atoms(*price, units.tick, managed.price))
                                || (matches_atoms(*total_lots, units.lot, managed.order.total)
                                    && repriced_atoms.is_some_and(|p| p != managed.price
                                        && matches_atoms(*price, units.tick, p)))
                                || (*price > 0 && reduced_atoms.is_some_and(|n|
                                    n < managed.order.filled && matches_atoms(*total_lots, units.lot, n))))
                            && intent.previous_price == Some(managed.price) => key,
                    Action::Cancel { key } if identical && intent.recoverable_cancel() => key,
                    _ => return Err("invalid exhausted command terms".into()),
                };
                if managed.generation != key.generation
                    || managed.reduce_only || !managed.order.terminal || managed.order.pending != Pending::None
                    || managed.order.total <= 0 || managed.order.total != managed.order.filled
                    || intent.receipt.is_some()
                    || state.requests.budget.reservations.get(&format!("core/{id}")).is_some_and(|r|
                        r.state != AttemptState::Resolved || intent.request_serial != Some(r.serial)
                            || r.purpose != intent.cost_kind().1)
                    || intent.rule_version > rules || intent.request_serial.is_none()
                    || intent.attempted_ns.is_none_or(|at| at < intent.created_ns
                        || intent.sent_ns.is_some_and(|sent| sent < at))
                {
                    return Err("recovered ambiguous command is not exhausted".into());
                }
                continue;
            }
            _ => continue,
        };
        let request = state.requests.budget.reservations.get(&format!("core/{id}"))
            .ok_or("recovered command lacks its request reservation")?;
        if request.state != expected || intent.request_serial != Some(request.serial)
            || request.purpose != intent.cost_kind().1
            || !state.orders.contains_key(&State::command_order_id(&intent.command))
            || intent.attempted_ns.is_none_or(|at| at < intent.created_ns
                || intent.sent_ns.is_some_and(|sent| sent < at))
        {
            return Err("recovered command conflicts with its attempt evidence".into());
        }
    }
    state.restore_runtime_indexes();
    state
        .ledger
        .validate_recovered_contract(&state.config.contract)?;
    state.validate_execution_ownership()?;
    state.validate_settled_reports()?;
    state.requests.budget.validate_restored()?;
    validate_bookings(&state, sequence, hash)?;
    state.operating_ledger.compact_recovered_metrics()?;
    state.archive_recovered_terminal_reports()?;
    state.release_recovered_send_state();
    state.position_confirmed = false;
    Ok((state, a.handback))
}

fn validate_bookings(state: &State, sequence_limit: u64, hash: [u8; 32]) -> Result<()> {
    let invalid = |reason: &str| reason.to_owned();
    let valid_operating_anchor = |anchor: &crate::engine::OperatingWalAnchor| {
        (2..=sequence_limit).contains(&anchor.sequence)
            && crate::journal::parse_hex(&anchor.chain_sha256).is_some()
            && (anchor.sequence != sequence_limit
                || anchor.chain_sha256 == crate::journal::hex(&hash))
    };
    if state
        .operating_ledger
        .closing
        .as_ref()
        .is_some_and(|closing| closing.position != 0)
    {
        return Err(invalid("operating close is not flat"));
    }
    for cut in state
        .operating_opening
        .iter()
        .chain(state.operating_ledger.closing.iter())
    {
        cut.validate(&state.config.contract)
            .map_err(|reason| invalid(&reason))?;
    }
    let opening_anchor = state
        .operating_opening
        .as_ref()
        .and_then(|opening| opening.wal_anchor.as_ref());
    if state.operating_opening.is_some()
        && opening_anchor.is_none_or(|anchor| !valid_operating_anchor(anchor))
    {
        return Err(invalid("operating opening disagrees with its WAL anchor"));
    }
    let in_operating_range = |sequence: u64| {
        opening_anchor.is_some_and(|anchor| sequence > anchor.sequence)
            && sequence <= sequence_limit
    };
    let projection = &state.operating_ledger;
    if let Some(closing) = &projection.closing
        && (closing.wal_anchor.as_ref().is_none_or(|anchor| {
            !valid_operating_anchor(anchor)
                || opening_anchor.is_none_or(|opening| anchor.sequence <= opening.sequence)
        }) || state
            .operating_opening
            .as_ref()
            .is_none_or(|opening| closing.completed_ns <= opening.completed_ns))
    {
        return Err(invalid(
            "operating close disagrees with its opening or WAL anchor",
        ));
    }
    let in_operating_range = |sequence| {
        in_operating_range(sequence)
            && projection
                .closing
                .as_ref()
                .and_then(|cut| cut.wal_anchor.as_ref())
                .is_none_or(|anchor| sequence <= anchor.sequence)
    };
    // The booking archive spans reopens. Validate the disjoint WAL
    // ranges first, then merge them with the ordered batches in one pass.
    let mut previous_end = None;
    for period in &projection.previous {
        let (Some(start), Some(end)) = (&period.opening.wal_anchor, &period.closing.wal_anchor)
        else {
            return Err(invalid("prior operating period lacks WAL anchors"));
        };
        period.opening.validate(&state.config.contract)?;
        period.closing.validate(&state.config.contract)?;
        if !valid_operating_anchor(start)
            || !valid_operating_anchor(end)
            || start.sequence >= end.sequence
            || period.closing.position != 0
            || period.opening.completed_ns >= period.closing.completed_ns
            || previous_end.is_some_and(|(seq, time)| {
                start.sequence <= seq || period.opening.completed_ns < time
            })
            || period
                .first_unprojected_sequence
                .is_some_and(|seq| seq <= start.sequence || seq > end.sequence)
        {
            return Err(invalid("invalid prior operating period"));
        }
        previous_end = Some((end.sequence, period.closing.completed_ns));
    }
    if previous_end.is_some_and(|(seq, time)| {
        opening_anchor.is_none_or(|start| start.sequence <= seq)
            || state
                .operating_opening
                .as_ref()
                .is_none_or(|cut| cut.completed_ns < time)
    }) {
        return Err(invalid("operating period overlaps previous close"));
    }
    let mut ranges = projection
        .previous
        .iter()
        .map(|period| {
            (
                period
                    .opening
                    .wal_anchor
                    .as_ref()
                    .expect("validated anchor")
                    .sequence,
                period
                    .closing
                    .wal_anchor
                    .as_ref()
                    .expect("validated anchor")
                    .sequence,
            )
        })
        .peekable();
    projection.visit_all_bookings(|sequence, _| {
        while ranges.peek().is_some_and(|&(_, end)| sequence > end) {
            ranges.next();
        }
        if ranges.peek().is_some_and(|&(start, _)| sequence > start) || in_operating_range(sequence)
        {
            Ok(())
        } else {
            Err("financial booking outside operating range".into())
        }
    })?;
    drop(ranges);
    if projection
        .first_unprojected_sequence
        .is_some_and(|sequence| !in_operating_range(sequence))
    {
        return Err(invalid(
            "financial projection lies outside its operating WAL range",
        ));
    }
    Ok(())
}
