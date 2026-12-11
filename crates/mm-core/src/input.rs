//! Normalized causal input to the shared kernel. Venue wire parsers live outside
//! this boundary. Frames preserve source order and evidence identities in WAL.
use crate::{
    Result,
    engine::{AccountHealth, Receipt},
    facts,
    joint::controller::Identity,
    ledger::Trade,
    request_budget,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Fact {
    /// Source identity for the batch.
    PublicObservation(PublicObservation),
    FundingForecast(facts::FundingForecast),
    FundingHistory(facts::FundingHistory),
    /// Position explicitly reported in a private Funding account update.
    FundingPosition { transaction_ms: u64, quantity_atoms: i64 },
    AuthorityObservation(AuthorityObservation),
    OfficialMark(facts::OfficialMark),
    ReferencePrice(facts::OfficialMark),
    PublicTrade(facts::PublicTrade),
    /// A late aggregate trade retained with its full observed mark for
    /// conditional statistical reconstruction. It never mutates the current
    /// market view or a decision that was already made.
    HistoricalPublicTrade(facts::PublicTrade),
    Ticker(facts::Ticker),
    BookSnapshot(facts::Snapshot),
    BookDelta(facts::Delta),
    BookInvalid(String),
    Fill {
        order_id: u64,
        generation: Option<u64>,
        trade: Trade,
    },
    /// An identified exchange-initiated execution, without a managed order.
    ForcedFill { trade: Trade },
    Receipt(Receipt),
    /// Actual private-stream terminal status, atomically ordered after the
    /// fills carried by that same message. Missing executions never become
    /// synthetic fills or resolve an outstanding command.
    OrderTerminal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transaction_ms: Option<u64>,
        order: crate::joint::control::OrderKey,
        total: i64,
        filled: i64,
        status: String,
        receipt: Option<Receipt>,
    },
    Cash {
        id: String,
        delta: i128,
        /// The amount as the venue reported it minus `delta`, exactly, in
        /// `10^-18` money units, when it has more decimals than the money
        /// unit (`crate::rounded_atoms`); see `Ledger::cash_event`.
        /// Left out when zero.
        #[serde(default, skip_serializing_if = "crate::ledger::is_zero")]
        residual: i128,
        /// A transfer, conversion or bonus, not trading income; see
        /// `engine::Event::Cash`. Left out when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        capital: bool,
        /// Venue-reported income record time. This does not establish the
        /// effective settlement time on the inventory path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_income_ms: Option<u64>,
    },
    Health(AccountHealth),
    SystemHealth(crate::health::SystemHealth),
    RequestCounters {
        time: request_budget::TimeRange,
        counters: Vec<request_budget::CounterSnapshot>,
    },
    Deadman {
        generation: u64,
        countdown_ms: u64,
    },
}
/// Configured bounds used by both the write driver and root admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountingTimePolicy {
    pub uncertainty_ms: u64,
    pub admission_ms: u64,
    pub timeout_ms: u64,
}
impl AccountingTimePolicy {
    pub fn range(self, wall_ms: u64) -> crate::Result<crate::request_budget::TimeRange> {
        if self.uncertainty_ms == 0 || self.timeout_ms == 0 || self.admission_ms < self.timeout_ms {
            return Err("invalid request accounting time policy".into());
        }
        Ok(crate::request_budget::TimeRange {
            lower_ms: wall_ms
                .checked_sub(self.uncertainty_ms)
                .ok_or("server interval underflow")?,
            upper_ms: wall_ms
                .checked_add(self.uncertainty_ms)
                .and_then(|time| time.checked_add(self.admission_ms))
                .and_then(|time| time.checked_add(self.timeout_ms))
                .ok_or("server interval overflow")?,
        })
    }
}

/// Verified official response metadata. Unknown validity stays unknown; this
/// record alone never grants model qualification or account authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityObservation {
    pub endpoint: String,
    pub evidence_hash: String,
    pub contract_sha256: String,
    pub receive_ns: u64,
    /// The local monotonic time just before the request of this response
    /// was handed to the transport, when the producer measured it: with
    /// `receive_ns`, one observed round trip of a real request on the
    /// order-entry channel (final design §6). None where it was not
    /// measured.
    pub request_started_ns: Option<u64>,
    pub wall_time_ns: Option<u64>,
    pub valid_until_ns: Option<u64>,
    pub clock_offset_ms: Option<(i64, i64)>,
    /// Present on clock proofs issued by the write driver's clock monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting_time_policy: Option<AccountingTimePolicy>,
    /// Actual exchangeInfo limits, keyed by their response-header dimension.
    /// Required current schema field; an empty map conveys no rate authority.
    pub rate_limits: BTreeMap<String, crate::request_budget::Limit>,
    pub max_open_orders: Option<u64>,
}
impl AuthorityObservation {
    /// Enclose a transaction's monotonic timestamp within this clock
    /// observation's validity interval. Receipt is always an upper bound.
    pub fn exchange_transaction_time_range(
        &self,
        exchange_ms: u64,
        receipt_ns: u64,
    ) -> Option<(u64, u64)> {
        if receipt_ns < self.receive_ns || receipt_ns >= self.valid_until_ns? {
            return None;
        }
        let (lower, upper) = self.exchange_clock_bounds_ns(exchange_ms)?;
        let upper = upper.min(receipt_ns);
        (self.receive_ns <= lower && lower <= upper).then_some((lower, upper))
    }


    pub fn exchange_clock_bounds_ns(&self, exchange_ms: u64) -> Option<(u64, u64)> {
        const NS_PER_MS: i128 = 1_000_000;
        if self.endpoint != "/fapi/v1/time" {
            return None;
        }
        let uncertainty = i128::from(self.accounting_time_policy?.uncertainty_ms);
        let (offset_lower, offset_upper) = self.clock_offset_ms?;
        if uncertainty == 0
            || i128::from(offset_lower) < -uncertainty
            || i128::from(offset_upper) > uncertainty
            || offset_lower > offset_upper
        {
            return None;
        }
        let anchor = i128::from(self.receive_ns) - i128::from(self.wall_time_ns?);
        let stamp = i128::from(exchange_ms) * NS_PER_MS;
        // Allow the millisecond rounding in the offset measurement and
        // clock anchor in addition to the transaction's timestamp bin.
        let lower = anchor + stamp - (uncertainty + 2) * NS_PER_MS;
        let upper = anchor + stamp + (uncertainty + 3) * NS_PER_MS;
        Some((u64::try_from(lower).ok()?, u64::try_from(upper).ok()?))
    }

    /// Conservative hull from current admission to the last dispatch under
    /// this proof. Core callers must also reject a latched endpoint fault.
    pub fn request_accounting_range(
        &self,
        now_ns: u64,
    ) -> Option<crate::request_budget::TimeRange> {
        if self.endpoint != "/fapi/v1/time" {
            return None;
        }
        let valid_until = self.valid_until_ns?;
        let elapsed = now_ns.checked_sub(self.receive_ns)?;
        if now_ns >= valid_until {
            return None;
        }
        let policy = self.accounting_time_policy?;
        let (lower, upper) = self.clock_offset_ms?;
        let uncertainty = i64::try_from(policy.uncertainty_ms).ok()?;
        if lower < -uncertainty || upper > uncertainty || lower > upper {
            return None;
        }
        let wall = self.wall_time_ns?;
        // The anchor is millisecond-quantized. Cover its rounding and the
        // monotonic-to-wall conversion rounding before applying driver bounds.
        let current_wall_ms = wall.checked_add(elapsed)? / 1_000_000;
        let last_wall_ms = wall.checked_add(valid_until.checked_sub(self.receive_ns)?)? / 1_000_000;
        let earliest = policy.range(current_wall_ms.checked_sub(2)?).ok()?;
        let latest = policy.range(last_wall_ms.checked_add(2)?).ok()?;
        Some(crate::request_budget::TimeRange {
            lower_ms: earliest.lower_ms,
            upper_ms: latest.upper_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicGap {
    ProcessRestart,
    InitialHistory,
    ConnectionChanged,
    SnapshotAwaitingBridge,
    SnapshotBridgeMissing,
    DepthParentGap,
    DepthReconstructing,
    DepthSnapshotRequired,
    AggregateTradeGap,
    LateHistorical,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicStream {
    DepthSnapshot,
    DepthDelta,
    AggregateTrade,
    BookTicker,
    Mark,
}
impl PublicStream {
    pub fn source(self) -> &'static str {
        match self {
            Self::DepthSnapshot | Self::DepthDelta => "public/depth",
            Self::AggregateTrade => "public/aggTrade",
            Self::BookTicker => "public/bookTicker",
            Self::Mark => "public/markPrice",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicObservation {
    pub stream: PublicStream,
    /// Persisted monotone ingress epoch; not a claim of historical continuity.
    pub epoch: u64,
    pub connection: Option<u32>,
    /// Monotonic reading before the transport assigns ordered receive times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_receive_ns: Option<u64>,
    pub environment: Option<String>,
    /// Late missing print retained as history evidence, never a current tick.
    pub historical: bool,
    pub event_id: String,
    pub native_sequence: Option<u64>,
    pub native_parent: Option<u64>,
    pub first_sequence: Option<u64>,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
    /// The event's identity: a hash of its stream, native identity, venue
    /// times and the content the kernel consumes, independent of connection,
    /// wrapper and receive time. It is the frame's `evidence_hash`.
    pub payload_sha256: String,
}
impl PublicObservation {
    pub fn validate(&self, frame: &Frame) -> Result<()> {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if frame.source != self.stream.source()
            || self.epoch == 0
            || self.event_id.is_empty()
            || self.event_id.len() > 128
            || self.native_sequence.is_none()
            || !hash(&self.payload_sha256)
            || self.payload_sha256 != frame.evidence_hash
        {
            return Err("public source identity/hash mismatch".into());
        }
        if self.stream == PublicStream::Mark
            && (self.transaction_ms.is_some() || self.native_sequence != self.event_ms)
        {
            return Err("Mark source position must be its exchange event time".into());
        }
        if self.stream == PublicStream::Mark
            && frame.facts.iter().filter(|fact| matches!(fact, Fact::OfficialMark(_))).count() != 1
        {
            return Err("Mark source frame must contain exactly one OfficialMark".into());
        }
        if self.sampled_receive_ns.is_some_and(|sampled| sampled > frame.receive_ns) {
            return Err("sampled public receive time exceeds the ordered receipt time".into());
        }
        if self
            .environment
            .as_deref()
            .is_some_and(|env| env != "live")
        {
            return Err("unknown public environment".into());
        }
        if self.historical
            && (self.stream != PublicStream::AggregateTrade
                || frame.facts.iter().any(|f| {
                    !matches!(
                        f,
                        Fact::PublicObservation(_) | Fact::HistoricalPublicTrade(_)
                    )
                }))
        {
            return Err("historical reference cannot mutate current market facts".into());
        }
        let compatible = |fact: &Fact| match fact {
            Fact::PublicObservation(_) | Fact::BookInvalid(_) => true,
            Fact::BookSnapshot(_) => self.stream == PublicStream::DepthSnapshot,
            Fact::BookDelta(_) => self.stream == PublicStream::DepthDelta,
            Fact::PublicTrade(_) => self.stream == PublicStream::AggregateTrade && !self.historical,
            Fact::HistoricalPublicTrade(_) => {
                self.stream == PublicStream::AggregateTrade && self.historical
            }
            Fact::Ticker(_) => self.stream == PublicStream::BookTicker,
            Fact::OfficialMark(_) | Fact::ReferencePrice(_) | Fact::FundingForecast(_) => {
                self.stream == PublicStream::Mark
            }
            _ => false,
        };
        if !frame.facts.iter().all(compatible) {
            return Err("public source carries facts of another stream".into());
        }
        let exchange = self
            .transaction_ms
            .or(self.event_ms)
            .map(|ms| {
                ms.checked_mul(1_000_000)
                    .ok_or("exchange timestamp overflow")
            })
            .transpose()?;
        if exchange != frame.exchange_time_ns {
            return Err("public exchange clock semantics mismatch".into());
        }
        Ok(())
    }
}
/// Replay identity for the canonical facts, persisted with Core state.
/// A rejected duplicate/conflict never becomes a new model observation.
///
/// Every public stream names its events by an exchange sequence that only
/// grows: `u` of a depth update, `lastUpdateId` of a snapshot, the aggregate
/// trade id, the book ticker's update id and the mark update's event time
/// (`PublicObservation::native_sequence`, required by `validate`). So an
/// event at or below what the cursor has accepted is a redelivery (a
/// reconnect replays the overlap between the last event accepted before it
/// and the first one after it), unless it is an id the cursor recorded as
/// missing; nothing else needs to be remembered, and no window size is
/// assumed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicCursor {
    pub epoch: u64,
    /// A fresh snapshot can repair current depth without identifying the past.
    pub history_incomplete: bool,
    pub last_receive_ns: u64,
    pub native_sequence: Option<u64>,
    pub reconstruction_until: Option<u64>,
    pub reconstruction_started_ns: Option<u64>,
    pub last: Option<PublicObservation>,
    pub gap: Option<PublicGap>,
    /// Aggregate-trade ids known to be missing, as the gaps the stream
    /// showed (one interval per gap, split by a late fill): its size is the
    /// number of gaps and fills observed, whatever their width, and it is
    /// held in Core state, so the checkpoint's size bound admits it. Ids
    /// before `origin_sequence` stay as history evidence (a late print of
    /// one is still that print) but no longer break the current history.
    pub missing_native_sequences: MissingIds,
    /// The native position at the latest declared history origin
    /// (`rebase_origin`): the current history is the ids after it.
    pub origin_sequence: Option<u64>,
    /// The highest native sequence of a current (non-historical) update this
    /// cursor accepted. A snapshot may move `native_sequence` below it; the
    /// updates up to it stay accepted.
    pub accepted_through: Option<u64>,
    /// The latest depth snapshot accepted: (ingress epoch, `lastUpdateId`).
    pub snapshot_through: Option<(u64, u64)>,
    /// SHA-256 chain over every identity this cursor accepted, in order:
    /// `H(previous || event id || 0 || payload hash)`.
    pub accepted_sha256: String,
}
/// Missing native ids as disjoint half-open intervals `start -> end`; a
/// persistent map, as Core copies its state for every transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingIds(imbl::OrdMap<u64, u64>);
impl MissingIds {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// The intervals recorded.
    pub fn len(&self) -> usize {
        self.0.len()
    }
    /// Whether any id at or after `id` is missing.
    pub fn any_at_or_after(&self, id: u64) -> bool {
        self.0.get_next(&id).is_some() || self.contains(id)
    }
    pub fn contains(&self, id: u64) -> bool {
        self.0.get_prev(&id).is_some_and(|(_, &end)| id < end)
    }
    /// Records `start..end` (disjoint from what is recorded: the ids follow
    /// everything accepted so far).
    pub fn insert(&mut self, start: u64, end: u64) {
        if start < end {
            self.0.insert(start, end);
        }
    }
    /// Removes one filled id, splitting its interval.
    pub fn remove(&mut self, id: u64) {
        let Some((&start, &end)) = self.0.get_prev(&id) else { return };
        if id >= end {
            return;
        }
        self.0.remove(&start);
        self.insert(start, id);
        self.insert(id + 1, end);
    }
}
impl PublicCursor {
    /// Whether `observation` was already accepted, by its native sequence. A
    /// redelivery of the last accepted event with other content is refused.
    pub fn duplicate(&self, observation: &PublicObservation) -> Result<bool> {
        let seen = match (observation.stream, observation.native_sequence) {
            (PublicStream::DepthSnapshot, Some(id)) => {
                self.snapshot_through.is_some_and(|through| (observation.epoch, id) <= through)
            }
            (_, Some(id)) => {
                self.accepted_through.is_some_and(|through| id <= through)
                    && !self.missing_native_sequences.contains(id)
            }
            (_, None) => false,
        };
        if seen
            && let Some(last) = &self.last
            && last.event_id == observation.event_id
            && last.payload_sha256 != observation.payload_sha256
        {
            return Err("conflicting payload for an already observed exchange event".into());
        }
        Ok(seen)
    }
    /// Reused exchange bytes may certify a newly fetched snapshot bridge.
    /// This is protocol reconstruction, never another model event.
    pub fn bridges_snapshot(&self, observation: &PublicObservation) -> bool {
        self.gap == Some(PublicGap::SnapshotAwaitingBridge)
            && observation.stream == PublicStream::DepthDelta
            && self.last.as_ref().is_some_and(|last| {
                last.stream == PublicStream::DepthSnapshot
                    && last.epoch == observation.epoch
                    && match (
                        observation.first_sequence,
                        last.native_sequence,
                        observation.native_sequence,
                    ) {
                        (Some(first), Some(snapshot), Some(end)) => {
                            first <= snapshot && snapshot <= end
                        }
                        _ => false,
                    }
            })
    }
    pub fn reconstructs_depth(&self, observation: &PublicObservation) -> bool {
        self.bridges_snapshot(observation)
            || (observation.stream == PublicStream::DepthDelta
                && observation.epoch == self.epoch
                && observation.native_parent == self.native_sequence
                && self
                    .reconstruction_until
                    .zip(observation.native_sequence)
                    .is_some_and(|(until, id)| {
                        self.native_sequence.is_some_and(|old| old < id) && id <= until
                    }))
    }
    /// Whether the stream's current history has every print: no identified
    /// gap, no missing id after the history origin, no depth reconstruction.
    pub fn prints_continuous(&self) -> bool {
        !self.identified_gap()
            && !self.missing_native_sequences.any_at_or_after(self.origin_sequence.map_or(0, |id| id.saturating_add(1)))
            && self.reconstruction_until.is_none()
    }
    pub fn identified_gap(&self) -> bool {
        self.gap
            .as_ref()
            .is_some_and(|g| *g != PublicGap::InitialHistory)
    }
    /// Declares the stream's history before its present position unknown,
    /// exactly as it is for a source seen for the first time. Only a gap whose
    /// stream has resumed is rebased: the connection is live again and its
    /// next native id is the successor of the last one, so a later hole is
    /// identified anew. A process restart the stream has not yet answered and
    /// every depth reconstruction state stay as they are: the first is not a
    /// position, the second is repaired by a snapshot and its bridge.
    ///
    /// The missing aggregate-trade ids stay recorded: a late print of one of
    /// them is still history evidence of that id. They precede the new
    /// origin (`origin_sequence`), so they do not break the history after it. No posterior may span this
    /// call; the kernel retires the model epoch in the same transaction.
    pub fn rebase_origin(&mut self) -> bool {
        if !self.can_rebase_origin() {
            return false;
        }
        self.gap = Some(PublicGap::InitialHistory);
        self.history_incomplete = true;
        self.origin_sequence = self.native_sequence;
        true
    }
    pub fn can_rebase_origin(&self) -> bool {
        matches!(self.gap, Some(
            PublicGap::ConnectionChanged | PublicGap::AggregateTradeGap | PublicGap::LateHistorical
        ))
    }
    pub fn observe(&mut self, observation: &PublicObservation, receive_ns: u64) -> Result<()> {
        let duplicate = self.duplicate(observation)?;
        if duplicate && !self.reconstructs_depth(observation) {
            return Ok(());
        }
        if observation.epoch < self.epoch || receive_ns < self.last_receive_ns {
            return Err("backward public source epoch/availability time".into());
        }
        if observation.historical
            && !observation
                .native_sequence
                .is_some_and(|id| self.missing_native_sequences.contains(id))
        {
            return Err("historical event is not an identified retained gap".into());
        }
        if !observation.historical
            && observation.stream != PublicStream::DepthSnapshot
            && self
                .native_sequence
                .zip(observation.native_sequence)
                .is_some_and(|(old, new)| new <= old)
            && !matches!(&self.last, Some(last) if last.stream == PublicStream::DepthSnapshot && observation.stream == PublicStream::DepthDelta && observation.native_sequence == self.native_sequence)
        {
            return Err("exchange event before the stream's accepted position".into());
        }
        if observation.stream == PublicStream::AggregateTrade
            && !observation.historical
            && let Some((old, new)) = self.native_sequence.zip(observation.native_sequence)
            && old.checked_add(1) != Some(new)
        {
            let first = old.checked_add(1).ok_or("aggregate trade id overflow")?;
            self.missing_native_sequences.insert(first, new);
            self.gap = Some(PublicGap::AggregateTradeGap);
        }
        if self.epoch == 0 {
            self.history_incomplete = true;
            self.gap = Some(PublicGap::InitialHistory);
        }
        if self.epoch != 0
            && observation.epoch != self.epoch
            && self.gap.is_none()
            && !(observation.stream == PublicStream::AggregateTrade
                && self
                    .native_sequence
                    .zip(observation.native_sequence)
                    .is_some_and(|(old, new)| old.checked_add(1) == Some(new)))
        {
            self.gap = Some(PublicGap::ConnectionChanged);
        }
        if observation.stream == PublicStream::DepthSnapshot {
            self.reconstruction_started_ns = Some(receive_ns);
            self.reconstruction_until = self
                .native_sequence
                .zip(observation.native_sequence)
                .and_then(|(old, snapshot)| (old > snapshot).then_some(old));
            self.gap = Some(PublicGap::SnapshotAwaitingBridge);
        } else if observation.stream == PublicStream::DepthDelta {
            match &self.last {
                Some(last)
                    if last.stream == PublicStream::DepthSnapshot
                        && last.epoch == observation.epoch =>
                {
                    let bridge = match (
                        observation.first_sequence,
                        observation.native_sequence,
                        last.native_sequence,
                    ) {
                        (Some(first), Some(end), Some(snapshot)) => {
                            first <= snapshot && snapshot <= end
                        }
                        _ => false,
                    };
                    self.gap = (!bridge).then(|| PublicGap::SnapshotBridgeMissing);
                }
                Some(last) if last.epoch == observation.epoch => {
                    if observation.native_parent != self.native_sequence {
                        self.gap = Some(PublicGap::DepthParentGap);
                    }
                }
                _ => self.gap = Some(PublicGap::DepthSnapshotRequired),
            }
        }
        if observation.stream == PublicStream::DepthDelta
            && let Some(until) = self.reconstruction_until
        {
            if observation.native_sequence.is_some_and(|id| id >= until) {
                self.reconstruction_until = None;
                if self.gap == Some(PublicGap::DepthReconstructing) {
                    self.gap = None;
                }
            } else if self.gap.is_none() {
                self.gap = Some(PublicGap::DepthReconstructing);
            }
        }
        if observation.stream == PublicStream::DepthDelta && self.gap.is_none() {
            self.reconstruction_started_ns = None;
        }
        self.epoch = observation.epoch;
        self.last_receive_ns = receive_ns;
        if observation.historical {
            let id = observation
                .native_sequence
                .ok_or("historical aggregate trade lacks native id")?;
            self.missing_native_sequences.remove(id);
            // After `rebase_origin` the missing ids precede the declared
            // origin: filling one identifies nothing about the history since.
            if self.gap != Some(PublicGap::InitialHistory) {
                self.gap = if self.missing_native_sequences.is_empty() {
                    None
                } else {
                    Some(PublicGap::LateHistorical)
                };
            }
        } else {
            self.native_sequence = observation.native_sequence.or(self.native_sequence);
            if let Some(id) = observation.native_sequence {
                if observation.stream == PublicStream::DepthSnapshot {
                    self.snapshot_through = self.snapshot_through.max(Some((observation.epoch, id)));
                } else {
                    self.accepted_through = self.accepted_through.max(Some(id));
                }
            }
            // The stream answered after a process restart: the unobserved
            // interval is now an identified hole at a known position.
            if self.gap == Some(PublicGap::ProcessRestart) {
                self.gap = Some(PublicGap::ConnectionChanged);
            }
        }
        self.last = Some(observation.clone());
        if duplicate {
            return Ok(());
        }
        {
            use sha2::{Digest, Sha256};
            let mut chain = Sha256::new();
            chain.update(self.accepted_sha256.as_bytes());
            chain.update(observation.event_id.as_bytes());
            chain.update([0]);
            chain.update(observation.payload_sha256.as_bytes());
            self.accepted_sha256 = format!("{:x}", chain.finalize());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    /// 本地唯一运行 ID，与采集该帧的 session/工具实例绑定，防止跨实例混淆。
    pub run_id: String,
    pub identity: Identity,
    pub source: String,
    /// Monotone ingress incarnation for this source; required in current WAL.
    pub epoch: u64,
    pub sequence: u64,
    /// 本地单调接收时间（ns），不得被出队后的 now 覆盖。
    pub receive_ns: u64,
    /// 本地墙钟时间（ns），用于延迟审计；0 表示来源未记录，不能用单调时钟代填。
    pub wall_time_ns: u64,
    /// 交易所报告时间（ns，Option；mark 消息中的 T 若为 nextFundingTime 不应被当作成交时刻）。
    pub exchange_time_ns: Option<u64>,
    pub evidence_hash: String,
    pub facts: Vec<Fact>,
}
pub fn is_funding_cash_identity(id: &str) -> bool {
    id.contains(":income:FUNDING_FEE:") || id.contains(":income:SPECIAL_FUNDING_FEE:")
}

impl Fact {
    pub fn is_funding_cash(&self) -> bool {
        matches!(self, Self::Cash { id, capital: false, .. } if is_funding_cash_identity(id))
    }
}

impl Frame {
    pub fn is_funding_cash_batch(&self) -> bool {
        !self.facts.is_empty() && self.facts.iter().all(Fact::is_funding_cash)
    }

    /// Return the canonical live print, never a history response or book batch.
    pub fn joint_aggregate_trade(&self) -> Result<Option<&facts::PublicTrade>> {
        let mut trades = self.facts.iter().filter_map(|fact| match fact {
            Fact::PublicTrade(trade) => Some(trade),
            _ => None,
        });
        let Some(trade) = trades.next() else {
            return Ok(None);
        };
        if trades.next().is_some()
            || trade.receive_ns != self.receive_ns
            || !self.facts.iter().any(|fact| {
                matches!(fact,
                    Fact::PublicObservation(native) if native.stream == PublicStream::AggregateTrade
                        && !native.historical && native.native_sequence == Some(trade.trade_id)
                        && self.source == native.stream.source()
                )
            })
        {
            return Err("aggregate trade differs from canonical source watermark".into());
        }
        trade.native_range()?;
        Ok(Some(trade))
    }

    /// Equal acquisition times share a batch. An ordering correction only
    /// establishes WAL order and does not supply an observation time.
    pub fn batch_trade_time_qualified(&self, previous: Option<&facts::PublicTrade>) -> bool {
        if self.source != PublicStream::AggregateTrade.source() {
            return true;
        }
        previous.is_none_or(|trade| trade.receive_ns <= self.receive_ns)
            && self.facts.iter().any(|fact| {
                matches!(fact, Fact::PublicObservation(observation)
                    if observation.stream == PublicStream::AggregateTrade
                        && !observation.historical
                        && observation.sampled_receive_ns == Some(self.receive_ns))
            })
    }

    pub fn validate(&self) -> Result<()> {
        self.identity.validate()?;
        if self.run_id.is_empty()
            || !matches!(
                self.source.as_str(),
                "public/depth"
                    | "public/aggTrade"
                    | "public/bookTicker"
                    | "public/markPrice"
                    | "public/transport"
                    | "public/transport/depth"
                    | "private/ORDER_TRADE_UPDATE"
                    | "private/TRADE_LITE"
                    | "private/ACCOUNT_UPDATE"
                    | "private/MARGIN_CALL"
                    | "private/ACCOUNT_CONFIG_UPDATE"
                    | "private/CONDITIONAL_ORDER_TRIGGER_REJECT"
                    | "private/STRATEGY_UPDATE"
                    | "private/GRID_UPDATE"
                    | "private/ALGO_UPDATE"
                    | "private/listenKeyExpired"
                    | "private/unknown"
                    | "private/transport"
                    | "private/history"
                    | "private/order-query"
                    | "official/fapi/v1/exchangeInfo"
                    | "recovery/account_refresh"
                    | "recovery/history"
            )
            || self.epoch == 0
            || self.sequence == 0
            || self.evidence_hash.len() != 64
            || !self.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid normalized evidence frame".into());
        }
        let mut provenance = false;
        for fact in &self.facts {
            if let Fact::PublicObservation(observation) = fact {
                if observation.epoch != self.epoch {
                    return Err("canonical/public ingress epoch mismatch".into());
                }
                if provenance {
                    return Err("multiple public source identities in one frame".into());
                }
                observation.validate(self)?;
                provenance = true;
            }
        }
        if self.source.starts_with("public/")
            && !provenance
            && !self
                .facts
                .iter()
                .all(|fact| matches!(fact, Fact::BookInvalid(_)))
        {
            return Err("public facts lack native source identity".into());
        }
        // One public depth update is one frame: the queue beliefs settle
        // the book one depth update at a time (final design §6), and the
        // state derived from it is formed once per committed frame.
        if self.source.starts_with("public/")
            && self.facts.iter()
                .filter(|fact| matches!(fact, Fact::BookSnapshot(_) | Fact::BookDelta(_)))
                .nth(1).is_some()
        {
            return Err("public frame carries more than one depth update".into());
        }
        if self.facts.iter().any(|fact| match fact {
            Fact::OfficialMark(value) | Fact::ReferencePrice(value) => {
                value.receive_ns != self.receive_ns
            }
            Fact::PublicTrade(value) | Fact::HistoricalPublicTrade(value) => {
                value.receive_ns != self.receive_ns
            }
            Fact::Ticker(value) => value.receive_ns != self.receive_ns,
            Fact::FundingForecast(value) => value.receive_ns != self.receive_ns,
            Fact::AuthorityObservation(value) => {
                value.receive_ns != self.receive_ns || value.evidence_hash != self.evidence_hash
            }
            Fact::BookSnapshot(value) => value.receive_ns != self.receive_ns,
            Fact::BookDelta(value) => value.receive_ns != self.receive_ns,
            _ => false,
        }) {
            return Err("market fact receive timestamp differs from frame".into());
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn only_resumed_public_gaps_can_start_a_new_history_origin() {
    for gap in [PublicGap::ConnectionChanged, PublicGap::AggregateTradeGap, PublicGap::LateHistorical] {
        let mut cursor = PublicCursor { gap: Some(gap), ..PublicCursor::default() };
        cursor.missing_native_sequences.insert(17, 18);
        assert!(cursor.can_rebase_origin());
        assert!(cursor.rebase_origin());
        assert!(!cursor.identified_gap());
        assert!(cursor.history_incomplete);
        assert!(cursor.missing_native_sequences.contains(17));
        assert!(!cursor.rebase_origin());
    }
    for gap in [
        PublicGap::ProcessRestart, PublicGap::InitialHistory,
        PublicGap::SnapshotAwaitingBridge, PublicGap::SnapshotBridgeMissing,
        PublicGap::DepthParentGap, PublicGap::DepthReconstructing, PublicGap::DepthSnapshotRequired,
    ] {
        let mut cursor = PublicCursor { gap: Some(gap), ..PublicCursor::default() };
        let original = cursor.clone();
        assert!(!cursor.can_rebase_origin());
        assert!(!cursor.rebase_origin());
        assert_eq!(cursor, original);
    }
}

#[cfg(test)]
fn test_observation(stream: PublicStream, epoch: u64, id: u64, historical: bool, content: u64) -> PublicObservation {
    PublicObservation {
        stream, epoch, connection: None, sampled_receive_ns: None, environment: None, historical,
        event_id: format!("{stream:?}:{id}"), native_sequence: Some(id), native_parent: None,
        first_sequence: None, event_ms: Some(id), transaction_ms: None,
        payload_sha256: format!("{content:064x}"),
    }
}

/// A gap of any width is recorded as one interval and filled id by id.
#[cfg(test)]
#[test]
fn a_wide_aggregate_trade_gap_is_recorded_and_can_be_filled() {
    let trade = |id, historical| test_observation(PublicStream::AggregateTrade, 1, id, historical, id);
    let mut cursor = PublicCursor::default();
    cursor.observe(&trade(1, false), 1).unwrap();
    cursor.observe(&trade(100_001, false), 2).unwrap();
    assert_eq!(cursor.gap, Some(PublicGap::AggregateTradeGap));
    assert!((2..100_001).step_by(9_999).all(|id| cursor.missing_native_sequences.contains(id)));
    assert!(!cursor.missing_native_sequences.contains(1) && !cursor.missing_native_sequences.contains(100_001));
    assert!(!cursor.duplicate(&trade(50_000, true)).unwrap());
    cursor.observe(&trade(50_000, true), 3).unwrap();
    assert!(!cursor.missing_native_sequences.contains(50_000));
    assert!(cursor.missing_native_sequences.contains(49_999) && cursor.missing_native_sequences.contains(50_001));
    assert!(cursor.duplicate(&trade(50_000, true)).unwrap());
    assert!(cursor.duplicate(&trade(100_001, false)).unwrap());
    // A live redelivery of a still missing id is not a duplicate: it is refused.
    assert!(cursor.observe(&trade(7, false), 4).is_err());
}

/// A reconnect replays the marks since the last accepted one: those are
/// dropped by their event time, the marks after them are not, and a replay
/// of the last one with other content is refused.
#[cfg(test)]
#[test]
fn a_reconnect_overlap_of_marks_is_dropped() {
    let mark = |epoch, ms, content| test_observation(PublicStream::Mark, epoch, ms, false, content);
    let mut cursor = PublicCursor::default();
    for (i, ms) in [1_000, 2_000, 3_000].into_iter().enumerate() {
        cursor.observe(&mark(1, ms, ms), i as u64).unwrap();
    }
    assert!(cursor.duplicate(&mark(2, 2_000, 2_000)).unwrap());
    assert!(cursor.duplicate(&mark(2, 3_000, 3_000)).unwrap());
    assert!(cursor.duplicate(&mark(2, 3_000, 9)).is_err());
    assert!(!cursor.duplicate(&mark(2, 4_000, 4_000)).unwrap());
    cursor.observe(&mark(2, 4_000, 4_000), 10).unwrap();
    assert!(!cursor.duplicate(&mark(2, 5_000, 5_000)).unwrap());
}

/// After a gap the stream's prints are not continuous; once the origin is
/// rebased, the ids missing before it no longer break the new history, and
/// a gap after it does again.
#[cfg(test)]
#[test]
fn a_rebased_origin_restores_continuity_after_a_gap() {
    let trade = |id| test_observation(PublicStream::AggregateTrade, 1, id, false, id);
    let mut cursor = PublicCursor::default();
    cursor.observe(&trade(1), 1).unwrap();
    cursor.observe(&trade(2), 2).unwrap();
    assert!(cursor.prints_continuous());
    cursor.observe(&trade(10), 3).unwrap();
    assert!(!cursor.prints_continuous());
    assert!(cursor.rebase_origin());
    assert_eq!(cursor.origin_sequence, Some(10));
    cursor.observe(&trade(11), 4).unwrap();
    assert!(cursor.prints_continuous());
    assert!(cursor.missing_native_sequences.contains(5));
    cursor.observe(&trade(20), 5).unwrap();
    assert!(!cursor.prints_continuous());
    assert!(cursor.missing_native_sequences.any_at_or_after(11));
}

/// A REST snapshot behind the updates already accepted: the updates from
/// it to the accepted position are redeliveries, yet they rebuild the book
/// (bridge, then the parent chain), and the stream resumes after them.
#[cfg(test)]
#[test]
fn a_snapshot_behind_the_accepted_updates_still_rebuilds() {
    let delta = |id: u64, first: u64, parent: u64| PublicObservation {
        native_parent: Some(parent), first_sequence: Some(first),
        ..test_observation(PublicStream::DepthDelta, 1, id, false, id)
    };
    let mut cursor = PublicCursor::default();
    cursor.observe(&delta(10, 1, 0), 1).unwrap();
    cursor.observe(&test_observation(PublicStream::DepthSnapshot, 1, 5, false, 5), 2).unwrap();
    assert_eq!(cursor.reconstruction_until, Some(10));
    for (step, update) in [delta(7, 4, 3), delta(10, 8, 7)].into_iter().enumerate() {
        assert!(cursor.duplicate(&update).unwrap() && cursor.reconstructs_depth(&update));
        cursor.observe(&update, 3 + step as u64).unwrap();
    }
    assert_eq!(cursor.reconstruction_until, None);
    assert_eq!(cursor.gap, None);
    let next = delta(12, 11, 10);
    assert!(!cursor.duplicate(&next).unwrap());
    cursor.observe(&next, 6).unwrap();
    assert_eq!(cursor.gap, None);
}
