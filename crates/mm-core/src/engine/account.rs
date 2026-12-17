//! Only facts and outstanding obligations cross process boundaries.
use super::*;

// Read whole by `open`. Written member by member (`Changes::account`): a
// member's name is the one this struct serializes it under.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Account<C = imbl::OrdMap<u64, Intent>> {
    config: Arc<Config>,
    config_ready: bool,
    handback: Option<crate::control::model::Watermark>,
    service_stop: Option<ServiceStop>,
    previous_service_stop: Option<ServiceStop>,
    service_identity: Option<ServiceIdentity>,
    private_cursors: imbl::OrdMap<String, (u64, String)>,
    source_epochs: BTreeMap<String, u64>,
    funding_history: Option<crate::facts::FundingHistory>,
    last_service_id: u64,
    services: imbl::OrdMap<u64, crate::service::Record>,
    adapter_binding: Option<String>,
    ledger: Ledger,
    orders: imbl::OrdMap<u64, ManagedOrder>,
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    settled_reports: crate::ledger::cold::Index<u64, TerminalReport>,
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
    /// The account file once kept every command ever issued (Tokyo
    /// 2026-12-17: 735 commands were 63% of a 1.3 MB file that was rewritten
    /// for every record). What the file carries is still paid for by every
    /// base, every account read and every recovery.
    ///
    /// A command stays durable while it is unresolved, while its order can
    /// still change (not terminal, a command of it pending, or its terminal
    /// report not yet settled), and, for a reduction, while its order is
    /// known at all: `venue_order_price` reads the reduction of a reduce-only
    /// order whenever the venue lists it. Every other resolved command is
    /// read only inside the run that issued it (the learner from its warm-up
    /// origin, the decision's sibling checks, diagnostics) and stays in
    /// memory for that run. A new process never reads it: its learner starts
    /// at its own origin, unsent commands do not survive a restart, and
    /// `identity_watermarks` refuses a reused id.
    fn durable_command(&self, intent: &Intent) -> bool {
        if matches!(intent.status,
            CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted | CommandStatus::Unknown)
        {
            return true;
        }
        let order_id = Self::command_order_id(&intent.command);
        let Some(managed) = self.orders.get(&order_id) else { return false };
        matches!(intent.command.action, Action::Reduce { .. })
            || !managed.order.terminal
            || managed.order.pending != Pending::None
            || self.terminal_reports.contains_key(&order_id)
            || self.pending_commands_for_order(order_id).next().is_some()
    }
}

// Members of `Account` and of its composites that are written from their
// typed values instead of from their JSON. `members` refuses a name that is
// not a member of the value it splits.
const LEDGER: &str = "ledger";
const ARCHIVED_TRADES: &str = "archived_trades";
const ARCHIVED_CASH: &str = "archived_cash";
const ORDERS: &str = "orders";
const TERMINAL_REPORTS: &str = "terminal_reports";
const SETTLED_REPORTS: &str = "settled_reports";
const COMMANDS: &str = "commands";
const SERVICES: &str = "services";
const TRANSPORT_EVIDENCE: &str = "transport_evidence";
const OPERATING_LEDGER: &str = "operating_ledger";
const PREVIOUS: &str = "previous";
const SEALED_BOOKINGS: &str = "sealed_bookings";
const BOOKINGS: &str = "bookings";
const ATTEMPTED: &str = "attempted";
const REQUESTS: &str = "requests";
const BUDGET: &str = "budget";
const USAGE: &str = "usage";
const RESERVATIONS: &str = "reservations";

type Raw = Box<serde_json::value::RawValue>;
type Mark = [u8; 32];

fn mark(raw: &serde_json::value::RawValue) -> Mark {
    use sha2::Digest;
    sha2::Sha256::digest(raw.get()).into()
}

/// JSON of a typed value, refused when a number in it is not finite.
fn raw<T: Serialize + ?Sized>(value: &T) -> Result<Raw> {
    crate::finite::check(value)?;
    serde_json::value::to_raw_value(value).map_err(crate::journal::err)
}

/// A map key as `serde_json` writes it in an object.
fn member_key<K: Serialize>(key: &K) -> Result<String> {
    match serde_json::to_value(key).map_err(crate::journal::err)? {
        serde_json::Value::String(text) => Ok(text),
        serde_json::Value::Number(number) => Ok(number.to_string()),
        _ => Err("account member key is neither text nor a number".into()),
    }
}

enum Member {
    Value(Raw),
    /// Named in `hold`: not serialized.
    Held,
    /// Omitted by the value's own `skip_serializing_if`.
    Absent,
}

/// The members of a struct in declaration order, under the names its
/// `Serialize` gives them, each as its own JSON. The members in `hold` are
/// named but not serialized: their owner writes them from typed values.
fn members<T: Serialize>(value: &T, hold: &[&'static str]) -> Result<Vec<(&'static str, Member)>> {
    let mut split = Split { hold, out: Vec::new() };
    value.serialize(&mut split).map_err(crate::journal::err)?;
    if let Some(name) = hold.iter().find(|name| !split.out.iter().any(|(member, _)| member == *name)) {
        return Err(format!("{name} is not a member of the account value it was held in"));
    }
    Ok(split.out)
}

struct Split<'a> {
    hold: &'a [&'static str],
    out: Vec<(&'static str, Member)>,
}

type SplitError = serde_json::Error;
type Never = serde::ser::Impossible<(), SplitError>;

fn not_a_struct() -> SplitError {
    serde::ser::Error::custom("account members are split from a struct")
}

macro_rules! refuse {
    ($($method:ident($($argument:ty),*);)*) => {
        $(fn $method(self, $(_: $argument),*) -> std::result::Result<(), SplitError> { Err(not_a_struct()) })*
    };
}

impl<'a, 'b> serde::Serializer for &'b mut Split<'a> {
    type Ok = ();
    type Error = SplitError;
    type SerializeSeq = Never;
    type SerializeTuple = Never;
    type SerializeTupleStruct = Never;
    type SerializeTupleVariant = Never;
    type SerializeMap = Never;
    type SerializeStruct = Self;
    type SerializeStructVariant = Never;
    refuse! {
        serialize_bool(bool); serialize_i8(i8); serialize_i16(i16); serialize_i32(i32); serialize_i64(i64);
        serialize_u8(u8); serialize_u16(u16); serialize_u32(u32); serialize_u64(u64);
        serialize_f32(f32); serialize_f64(f64); serialize_char(char); serialize_str(&str);
        serialize_bytes(&[u8]); serialize_none(); serialize_unit(); serialize_unit_struct(&'static str);
        serialize_unit_variant(&'static str, u32, &'static str);
    }
    fn serialize_some<T: Serialize + ?Sized>(self, _: &T) -> std::result::Result<(), SplitError> {
        Err(not_a_struct())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> std::result::Result<(), SplitError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self, _: &'static str, _: u32, _: &'static str, _: &T,
    ) -> std::result::Result<(), SplitError> {
        Err(not_a_struct())
    }
    fn serialize_seq(self, _: Option<usize>) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
    fn serialize_tuple(self, _: usize) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
    fn serialize_tuple_variant(
        self, _: &'static str, _: u32, _: &'static str, _: usize,
    ) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
    fn serialize_map(self, _: Option<usize>) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> std::result::Result<Self, SplitError> {
        Ok(self)
    }
    fn serialize_struct_variant(
        self, _: &'static str, _: u32, _: &'static str, _: usize,
    ) -> std::result::Result<Never, SplitError> {
        Err(not_a_struct())
    }
}

impl<'a, 'b> serde::ser::SerializeStruct for &'b mut Split<'a> {
    type Ok = ();
    type Error = SplitError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> std::result::Result<(), SplitError> {
        let member = if self.hold.contains(&key) {
            Member::Held
        } else {
            Member::Value(raw(value).map_err(serde::ser::Error::custom)?)
        };
        self.out.push((key, member));
        Ok(())
    }
    fn skip_field(&mut self, key: &'static str) -> std::result::Result<(), SplitError> {
        self.out.push((key, Member::Absent));
        Ok(())
    }
    fn end(self) -> std::result::Result<(), SplitError> {
        Ok(())
    }
}

/// What the file carries for one member written from its JSON: the digest
/// of the whole and, when it is an object, of each of its members.
struct Kept {
    whole: Mark,
    entries: Option<BTreeMap<String, Mark>>,
}

type Kepts = BTreeMap<&'static str, Kept>;

/// The account as the ledger file carries it after the last persisted
/// record: the persistent maps themselves, which share their structure with
/// the next state, and digests of the members that are small or bounded.
/// The next record writes what differs from it.
#[derive(Default)]
struct Image {
    account: Kepts,
    ledger: Option<Ledger>,
    ledger_members: Kepts,
    settled_reports: crate::ledger::cold::Index<u64, TerminalReport>,
    orders: imbl::OrdMap<u64, ManagedOrder>,
    terminal_reports: imbl::OrdMap<u64, TerminalReport>,
    services: imbl::OrdMap<u64, crate::service::Record>,
    /// Every command of the run, durable or not.
    commands: imbl::OrdMap<u64, Intent>,
    /// The commands the file carries (`State::durable_command`).
    durable: BTreeSet<u64>,
    /// The commands of each order: a change to an order, to its terminal
    /// report or to one of its commands can change which of them are durable.
    by_order: BTreeMap<u64, BTreeSet<u64>>,
    transport_evidence: imbl::OrdMap<u64, String>,
    operating_members: Kepts,
    previous: imbl::Vector<Arc<crate::operating_ledger::ClosedPeriod>>,
    bookings: imbl::OrdMap<u64, crate::operating_ledger::BookingBatch>,
    attempted: imbl::OrdSet<u64>,
    request_members: Kepts,
    budget_members: Kepts,
    usage: imbl::OrdMap<String, imbl::OrdMap<u64, crate::request_budget::Usage>>,
    reservations: imbl::OrdMap<String, crate::request_budget::Reservation>,
}

/// The writer's image of its own file. Empty until this process has
/// published a base, and again after any failed write: the next record
/// then carries a base.
#[derive(Default)]
pub(super) struct Persisted {
    last: Option<Image>,
}

impl Persisted {
    pub(super) fn reset(&mut self) {
        self.last = None;
    }
}

/// One record's changes to the file. `fresh`: the file carries nothing yet,
/// every member is written whole and the patch is a base.
struct Changes {
    patch: crate::journal::Patch,
    fresh: bool,
}

fn joined<'a>(path: &[&'a str], name: &'a str) -> Vec<&'a str> {
    let mut joined = path.to_vec();
    joined.push(name);
    joined
}

impl Changes {
    /// One member from its JSON. An object that was an object before is
    /// written member by member; anything else is written whole.
    fn member(&mut self, path: &[&str], value: &serde_json::value::RawValue, kept: &mut Option<Kept>) -> Result<()> {
        let whole = mark(value);
        if kept.as_ref().is_some_and(|kept| kept.whole == whole) {
            return Ok(());
        }
        let entries = if value.get().starts_with('{') { Some(crate::journal::object_members(value)?) } else { None };
        let marks = entries.as_ref().map(|entries| entries.iter().map(|(key, value)| (key.clone(), mark(value))).collect::<BTreeMap<_, _>>());
        match (kept.as_ref().and_then(|kept| kept.entries.as_ref()), &entries, &marks) {
            (Some(old), Some(entries), Some(marks)) => {
                // In the order of the value: a key that is new goes last in
                // the file, behind the keys new before it.
                for (key, value) in entries {
                    if old.get(key) != marks.get(key) {
                        self.patch.put(&joined(path, key), value)?;
                    }
                }
                for key in old.keys().filter(|key| !marks.contains_key(*key)) {
                    self.patch.del(&joined(path, key))?;
                }
            }
            _ => self.patch.put(path, value)?,
        }
        *kept = Some(Kept { whole, entries: marks });
        Ok(())
    }

    /// The members of a struct that are not in `hold`. `path` names the
    /// struct from the root.
    fn members<T: Serialize>(&mut self, path: &[&str], value: &T, hold: &[&'static str], kept: &mut Kepts) -> Result<()> {
        if self.fresh && !path.is_empty() {
            self.patch.put(path, &raw(&BTreeMap::<String, ()>::new())?)?;
        }
        for (name, member) in members(value, hold)? {
            match member {
                Member::Held => {}
                Member::Absent => {
                    if kept.remove(name).is_some() {
                        self.patch.del(&joined(path, name))?;
                    }
                }
                Member::Value(value) => {
                    let mut slot = kept.remove(name);
                    self.member(&joined(path, name), &value, &mut slot)?;
                    kept.extend(slot.map(|slot| (name, slot)));
                }
            }
        }
        Ok(())
    }

    /// A persistent map whose values compare: the entries that differ.
    fn map<V: Serialize + PartialEq + Clone>(
        &mut self, path: &[&str], old: &mut imbl::OrdMap<u64, V>, new: &imbl::OrdMap<u64, V>,
    ) -> Result<()> {
        use imbl::ordmap::DiffItem;
        if self.fresh {
            self.patch.put(path, &raw(new)?)?;
        } else {
            for change in old.diff(new) {
                match change {
                    DiffItem::Add(id, value) | DiffItem::Update { new: (id, value), .. } => {
                        self.patch.put(&joined(path, &id.to_string()), &raw(value)?)?
                    }
                    DiffItem::Remove(id, _) => self.patch.del(&joined(path, &id.to_string()))?,
                }
            }
        }
        *old = new.clone();
        Ok(())
    }

    /// A cold index: the leaves that differ from the root last written.
    fn index<K, V>(
        &mut self, path: &[&str], old: &mut crate::ledger::cold::Index<K, V>, new: &crate::ledger::cold::Index<K, V>,
    ) -> Result<()>
    where
        K: Serialize + serde::de::DeserializeOwned + Eq + Clone,
        V: Serialize + serde::de::DeserializeOwned + Clone,
    {
        if self.fresh {
            self.patch.put(path, &raw(new)?)?;
        } else if *old != *new {
            let patch = &mut self.patch;
            new.changes(old, &mut |key, value| {
                let member = member_key(key)?;
                match value {
                    Some(value) => patch.put(&joined(path, &member), &raw(value)?),
                    None => patch.del(&joined(path, &member)),
                }
            })?;
        }
        *old = new.clone();
        Ok(())
    }

    /// The durable commands and their transport evidence.
    ///
    /// Whether a command is durable depends on the command, on its order,
    /// on that order's terminal report and on the other commands of the
    /// order (`State::durable_command`), so the commands examined are those
    /// that changed and all commands of every order one of these changed
    /// for. Evidence is carried for durable commands only: it is examined
    /// where it changed and where its command became or ceased to be durable.
    fn commands(&mut self, s: &State, image: &mut Image) -> Result<()> {
        use imbl::ordmap::DiffItem;
        if self.fresh {
            let kept: BTreeMap<u64, &Intent> = s.commands.iter()
                .filter(|(_, intent)| s.durable_command(intent))
                .map(|(&id, intent)| (id, intent))
                .collect();
            self.patch.put(&[COMMANDS], &raw(&kept)?)?;
            image.durable = kept.keys().copied().collect();
            image.by_order.clear();
            for (&id, intent) in &s.commands {
                image.by_order.entry(State::command_order_id(&intent.command)).or_default().insert(id);
            }
            // Read only for the command it belongs to (`TransportResponse`).
            let evidence: BTreeMap<u64, &String> = s.transport_evidence.iter()
                .filter(|(id, _)| image.durable.contains(id))
                .map(|(&id, evidence)| (id, evidence))
                .collect();
            self.patch.put(&[TRANSPORT_EVIDENCE], &raw(&evidence)?)?;
        } else {
            let mut orders = BTreeSet::new();
            let mut changed = BTreeSet::new();
            for change in image.commands.diff(&s.commands) {
                let (id, old, new) = match change {
                    DiffItem::Add(id, new) => (*id, None, Some(new)),
                    DiffItem::Update { old: (id, old), new: (_, new) } => (*id, Some(old), Some(new)),
                    DiffItem::Remove(id, old) => (*id, Some(old), None),
                };
                if let Some(old) = old {
                    let order = State::command_order_id(&old.command);
                    if let Some(ids) = image.by_order.get_mut(&order) {
                        ids.remove(&id);
                        if ids.is_empty() {
                            image.by_order.remove(&order);
                        }
                    }
                    orders.insert(order);
                }
                if let Some(new) = new {
                    let order = State::command_order_id(&new.command);
                    image.by_order.entry(order).or_default().insert(id);
                    orders.insert(order);
                }
                changed.insert(id);
            }
            for change in image.orders.diff(&s.orders) {
                match change {
                    DiffItem::Add(id, _) | DiffItem::Update { new: (id, _), .. } | DiffItem::Remove(id, _) => orders.insert(*id),
                };
            }
            if !image.terminal_reports.ptr_eq(&s.terminal_reports) {
                // Only the presence of a report matters. The unsettled
                // reports are few: both key sets are walked.
                orders.extend(image.terminal_reports.keys().filter(|id| !s.terminal_reports.contains_key(*id)));
                orders.extend(s.terminal_reports.keys().filter(|id| !image.terminal_reports.contains_key(*id)));
            }
            let mut examined = changed.clone();
            for order in &orders {
                examined.extend(image.by_order.get(order).into_iter().flatten());
            }
            // Commands whose durability changed, with what it was before.
            let mut flipped = BTreeMap::new();
            for id in examined {
                match s.commands.get(&id).filter(|intent| s.durable_command(intent)) {
                    Some(intent) => {
                        let new = image.durable.insert(id);
                        if new || changed.contains(&id) {
                            self.patch.put(&[COMMANDS, &id.to_string()], &raw(intent)?)?;
                        }
                        if new {
                            flipped.insert(id, false);
                        }
                    }
                    None => {
                        if image.durable.remove(&id) {
                            self.patch.del(&[COMMANDS, &id.to_string()])?;
                            flipped.insert(id, true);
                        }
                    }
                }
            }
            let mut evidence: BTreeSet<u64> = flipped.keys().copied().collect();
            for change in image.transport_evidence.diff(&s.transport_evidence) {
                match change {
                    DiffItem::Add(id, _) | DiffItem::Update { new: (id, _), .. } | DiffItem::Remove(id, _) => evidence.insert(*id),
                };
            }
            for id in evidence {
                let was_durable = flipped.get(&id).copied().unwrap_or_else(|| image.durable.contains(&id));
                let carried = if was_durable { image.transport_evidence.get(&id) } else { None };
                let wanted = if image.durable.contains(&id) { s.transport_evidence.get(&id) } else { None };
                match wanted {
                    Some(wanted) if carried != Some(wanted) => {
                        self.patch.put(&[TRANSPORT_EVIDENCE, &id.to_string()], &raw(wanted)?)?
                    }
                    None if carried.is_some() => self.patch.del(&[TRANSPORT_EVIDENCE, &id.to_string()])?,
                    _ => {}
                }
            }
        }
        image.commands = s.commands.clone();
        image.transport_evidence = s.transport_evidence.clone();
        Ok(())
    }

    /// The whole account: every member that differs from `image`, which
    /// becomes the image of the file with this record.
    fn account(&mut self, s: &State, image: &mut Image, handback: Option<&crate::control::model::Watermark>) -> Result<()> {
        let account = Account {
            config: s.config.clone(),
            config_ready: s.config.requests.budget.ready,
            handback: handback.cloned(),
            service_stop: s.service_stop.clone(),
            previous_service_stop: s.previous_service_stop.clone(),
            service_identity: s.service_identity.clone(),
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
            services: s.services.clone(),
            adapter_binding: s.adapter_binding.clone(),
            ledger: s.ledger.clone(),
            orders: s.orders.clone(),
            terminal_reports: s.terminal_reports.clone(),
            settled_reports: s.settled_reports.clone(),
            // Written by `commands`, from the commands that are durable.
            commands: (),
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
            // Written by `commands`, for the commands that are durable.
            transport_evidence: imbl::OrdMap::new(),
            requests: s.requests.clone(),
            reduce_halts: s.reduce_halts.clone(),
            last_reduce_refusal: s.last_reduce_refusal.clone(),
        };
        // A bounded map without value equality is written from its JSON,
        // entry by entry, and not serialized at all while it is the map
        // last written.
        let fresh = self.fresh;
        let unchanged = |same: bool, name: &'static str| (!fresh && same).then_some(name);
        let mut hold = vec![LEDGER, ORDERS, SETTLED_REPORTS, COMMANDS, OPERATING_LEDGER, TRANSPORT_EVIDENCE, REQUESTS];
        hold.extend(unchanged(image.services.ptr_eq(&s.services), SERVICES));
        hold.extend(unchanged(image.terminal_reports.ptr_eq(&s.terminal_reports), TERMINAL_REPORTS));
        self.members(&[], &account, &hold, &mut image.account)?;
        self.commands(s, image)?;
        self.map(&[ORDERS], &mut image.orders, &s.orders)?;
        image.services = s.services.clone();
        image.terminal_reports = s.terminal_reports.clone();
        self.index(&[SETTLED_REPORTS], &mut image.settled_reports, &s.settled_reports)?;

        // The hot trade and cash maps are bounded by the ledger itself
        // (`prepare_trade_frame`, `prepare_cash_frame`); what grows is in
        // its two archives.
        if self.fresh || image.ledger.as_ref() != Some(&s.ledger) {
            let mut archives = image.ledger.take().map(|ledger| (ledger.archived_trades, ledger.archived_cash)).unwrap_or_default();
            self.members(&[LEDGER], &s.ledger, &[ARCHIVED_TRADES, ARCHIVED_CASH], &mut image.ledger_members)?;
            self.index(&[LEDGER, ARCHIVED_TRADES], &mut archives.0, &s.ledger.archived_trades)?;
            self.index(&[LEDGER, ARCHIVED_CASH], &mut archives.1, &s.ledger.archived_cash)?;
            image.ledger = Some(s.ledger.clone());
        }

        // Sealing moves the oldest hot batches into one new block and is
        // the only removal from `bookings`: the sealed blocks are read back
        // only for a record that removed a hot batch.
        let operating = &s.operating_ledger;
        let none_sealed = image.bookings.ptr_eq(&operating.bookings)
            || image.bookings.keys().all(|sequence| operating.bookings.contains_key(sequence));
        let mut hold = vec![ATTEMPTED];
        hold.extend(unchanged(none_sealed, SEALED_BOOKINGS));
        hold.extend(unchanged(image.bookings.ptr_eq(&operating.bookings), BOOKINGS));
        hold.extend(unchanged(image.previous.ptr_eq(&operating.previous), PREVIOUS));
        self.members(&[OPERATING_LEDGER], operating, &hold, &mut image.operating_members)?;
        image.bookings = operating.bookings.clone();
        image.previous = operating.previous.clone();
        // One identity per attempted command of the period: appended, and
        // emptied when the period closes.
        if self.fresh || (operating.attempted.is_empty() && !image.attempted.is_empty()) {
            self.patch.put(&[OPERATING_LEDGER, ATTEMPTED], &raw(&operating.attempted)?)?;
        } else {
            let (mut added, mut removed) = (Vec::new(), Vec::new());
            for change in image.attempted.diff(&operating.attempted) {
                match change {
                    imbl::ordset::DiffItem::Add(id) => added.push(*id),
                    imbl::ordset::DiffItem::Remove(id) => removed.push(*id),
                }
            }
            if !removed.is_empty() {
                self.patch.pull(&[OPERATING_LEDGER, ATTEMPTED], &raw(&removed)?)?;
            }
            if !added.is_empty() {
                self.patch.push(&[OPERATING_LEDGER, ATTEMPTED], &raw(&added)?)?;
            }
        }
        image.attempted = operating.attempted.clone();

        // Usage and reservations are bounded by the venue's own windows
        // (`RequestBudget`).
        let budget = &s.requests.budget;
        self.members(&[REQUESTS], &s.requests, &[BUDGET], &mut image.request_members)?;
        let mut hold = Vec::new();
        hold.extend(unchanged(image.usage.ptr_eq(&budget.usage), USAGE));
        hold.extend(unchanged(image.reservations.ptr_eq(&budget.reservations), RESERVATIONS));
        self.members(&[REQUESTS, BUDGET], budget, &hold, &mut image.budget_members)?;
        image.usage = budget.usage.clone();
        image.reservations = budget.reservations.clone();
        Ok(())
    }
}

/// What the record that produced `s` writes to the account ledger.
///
/// A delta carries the members that differ from the file as `persisted`
/// knows it; a base carries the whole account, built by the same code from
/// an empty image, so a base and a base followed by its deltas hold the same
/// members by construction. `base`: the journal needs one (`Journal::base_due`).
/// Without an image of the file a base is written whatever `base` says. A
/// delta that cannot be formed is reported and replaced by a base, which
/// states the account whole and refuses whatever a delta must refuse.
pub(super) fn encode(
    s: &State,
    persisted: &mut Persisted,
    handback: Option<&crate::control::model::Watermark>,
    base: bool,
) -> Result<crate::journal::Body> {
    if !base && let Some(image) = persisted.last.as_mut() {
        let mut changes = Changes { patch: Default::default(), fresh: false };
        match changes.account(s, image, handback) {
            Ok(()) => return Ok(crate::journal::Body::Delta(changes.patch.delta())),
            Err(reason) => eprintln!("account ledger delta refused, writing a base: {reason}"),
        }
    }
    // An image a failed delta has half advanced describes no file.
    persisted.last = None;
    let mut image = Image::default();
    let mut changes = Changes { patch: Default::default(), fresh: true };
    changes.account(s, &mut image, handback)?;
    let body = changes.patch.base()?;
    persisted.last = Some(image);
    Ok(crate::journal::Body::Base(body))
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
    state.source_epochs = a.source_epochs;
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
