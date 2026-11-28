//! Normalized causal input to the shared kernel. Venue wire parsers live outside
//! this boundary. Frames preserve source order and evidence identities in WAL.
use crate::{
    Result,
    engine::{AccountHealth, Receipt},
    facts,
    joint::{control::Delivered, controller::Identity},
    ledger::Trade,
    request_budget,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Fact {
    /// Source identity for the batch; original bytes remain in the evidence WAL.
    PublicObservation(PublicObservation),
    FundingForecast(facts::FundingForecast),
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
        trade: Trade,
    },
    Receipt(Receipt),
    /// Actual private-stream terminal status, atomically ordered after the
    /// fills carried by that same message. Missing executions never become
    /// synthetic fills or resolve an outstanding command.
    OrderTerminal {
        order: crate::joint::market::OrderKey,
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
    pub wall_time_ns: Option<u64>,
    pub valid_until_ns: Option<u64>,
    pub clock_offset_ms: Option<(i64, i64)>,
    /// Present on clock proofs issued by the write driver's clock monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting_time_policy: Option<AccountingTimePolicy>,
    /// Actual exchangeInfo limits, keyed by their response-header dimension.
    /// Required current schema field; an empty map conveys no rate authority.
    pub rate_limits: BTreeMap<String, crate::request_budget::Limit>,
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

    /// Bound a scheduled exchange timestamp only while the clock proof covers
    /// its entire possible monotonic interval.
    pub(crate) fn scheduled_exchange_time_range(&self, exchange_ms: u64) -> Option<(u64, u64)> {
        let (lower, upper) = self.exchange_clock_bounds_ns(exchange_ms)?;
        (self.receive_ns <= lower && upper < self.valid_until_ns?).then_some((lower, upper))
    }

    fn exchange_clock_bounds_ns(&self, exchange_ms: u64) -> Option<(u64, u64)> {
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
    /// Hash of normalized exchange payload, independent of wrapper/receive time.
    pub payload_sha256: String,
    pub raw_sha256: String,
}
impl PublicObservation {
    pub fn validate(&self, frame: &Frame) -> Result<()> {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if frame.source != self.stream.source()
            || self.epoch == 0
            || self.event_id.is_empty()
            || self.event_id.len() > 128
            || !hash(&self.payload_sha256)
            || self.raw_sha256 != frame.evidence_hash
        {
            return Err("public source identity/hash mismatch".into());
        }
        if self.stream == PublicStream::Mark && self.transaction_ms.is_some() {
            return Err("funding schedule is not an exchange transaction clock".into());
        }
        if self.sampled_receive_ns.is_some_and(|sampled| sampled > frame.receive_ns) {
            return Err("sampled public receive time exceeds the ordered receipt time".into());
        }
        if self
            .environment
            .as_deref()
            .is_some_and(|env| !matches!(env, "live" | "demo"))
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
/// Bounded replay identity for the canonical facts, persisted with Core state.
/// A rejected duplicate/conflict never becomes a new model observation.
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
    /// Exact recent native ids known to be missing. A wider gap cannot be
    /// certified from the retained identity window and needs external history.
    #[serde(default)]
    pub missing_native_sequences: std::collections::BTreeSet<u64>,
    /// Persistent collections: Core copies its whole state for every
    /// transaction, and these two hold the identity window of every source.
    pub recent: imbl::OrdMap<String, String>,
    pub order: imbl::Vector<String>,
    /// SHA-256 chain over every identity this cursor accepted, in order:
    /// `H(previous || event id || 0 || payload hash)`. It names the window
    /// above (and the history before it) without serializing 256 entries.
    #[serde(default)]
    pub accepted_sha256: String,
}
pub const PUBLIC_IDENTITY_WINDOW: usize = 256;
impl PublicCursor {
    /// Everything of each cursor that identifies its state, with the identity
    /// window named by its chain (`accepted_sha256`) instead of its entries.
    pub fn identities(
        sources: &std::collections::BTreeMap<String, PublicCursor>,
    ) -> Vec<(&String, impl Serialize + '_)> {
        sources
            .iter()
            .map(|(source, cursor)| {
                (
                    source,
                    (
                        cursor.epoch,
                        cursor.history_incomplete,
                        cursor.last_receive_ns,
                        cursor.native_sequence,
                        cursor.reconstruction_until,
                        cursor.reconstruction_started_ns,
                        &cursor.last,
                        &cursor.gap,
                        &cursor.missing_native_sequences,
                        cursor.order.len(),
                        &cursor.accepted_sha256,
                    ),
                )
            })
            .collect()
    }
    pub fn duplicate(&self, observation: &PublicObservation) -> Result<bool> {
        if let Some(hash) = self.recent.get(&observation.event_id) {
            return if hash == &observation.payload_sha256 {
                Ok(true)
            } else {
                Err("conflicting payload for an already observed exchange event".into())
            };
        }
        Ok(false)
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
    /// them is still history evidence of that id. No posterior may span this
    /// call; the kernel retires the model epoch in the same transaction.
    pub fn rebase_origin(&mut self) -> bool {
        match self.gap {
            Some(
                PublicGap::ConnectionChanged
                | PublicGap::AggregateTradeGap
                | PublicGap::LateHistorical,
            ) => {
                self.gap = Some(PublicGap::InitialHistory);
                self.history_incomplete = true;
                true
            }
            _ => false,
        }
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
                .is_some_and(|id| self.missing_native_sequences.contains(&id))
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
            return Err("old exchange event outside retained identity window".into());
        }
        if observation.stream == PublicStream::AggregateTrade
            && !observation.historical
            && let Some((old, new)) = self.native_sequence.zip(observation.native_sequence)
            && old.checked_add(1) != Some(new)
        {
            let first = old.checked_add(1).ok_or("aggregate trade id overflow")?;
            let missing = new.saturating_sub(first);
            if missing == 0 || missing as usize >= PUBLIC_IDENTITY_WINDOW {
                self.missing_native_sequences.clear();
                self.history_incomplete = true;
            } else {
                self.missing_native_sequences.extend(first..new);
            }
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
            self.missing_native_sequences.remove(&id);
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
        self.recent.insert(
            observation.event_id.clone(),
            observation.payload_sha256.clone(),
        );
        self.order.push_back(observation.event_id.clone());
        if self.order.len() > PUBLIC_IDENTITY_WINDOW {
            if let Some(old) = self.order.pop_front() {
                self.recent.remove(&old);
            }
        }
        Ok(())
    }
}
/// The same released joint law consumes this frame after its real facts have
/// applied, within the same Core transaction and durable WAL record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointFrame {
    pub observation: crate::joint::belief_qvi::JointObservation,
    pub flow_id: String,
    pub support: crate::contracts::SupportDomain,
    pub maximum_market_age_ns: u64,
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
    pub delivered: Option<Delivered>,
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

    /// Return the exact cash of an income batch containing only Funding.
    /// A batch is a single receipt with no implied physical ordering.
    pub fn settled_funding_cash(&self, money_decimals: u8) -> Result<BTreeMap<String, i128>> {
        if !self.is_funding_cash_batch() {
            return Ok(BTreeMap::new());
        }
        let extra = crate::RESIDUAL_DECIMALS.checked_sub(money_decimals)
            .ok_or("funding precision exceeds the ledger unit")?;
        let units = 10_i128.pow(u32::from(extra));
        let mut settlements = BTreeMap::new();
        for fact in &self.facts {
            let Fact::Cash { id, delta, residual, .. } = fact else {
                unreachable!("funding batch consists of cash facts");
            };
            let cash = delta.checked_mul(units)
                .and_then(|amount| amount.checked_add(*residual))
                .ok_or("exact funding cash overflow")?;
            if settlements.insert(id.clone(), cash).is_some_and(|prior| prior != cash) {
                return Err("conflicting cash amounts for a funding identity".into());
            }
        }
        Ok(settlements)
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

    /// Whether this receipt can enter a continuous observation law on the
    /// recorded receive clock. Ordering corrections only establish WAL order.
    pub fn continuous_trade_time_qualified(&self, previous: Option<&facts::PublicTrade>) -> bool {
        if self.source != PublicStream::AggregateTrade.source() {
            return true;
        }
        previous.is_none_or(|trade| trade.receive_ns < self.receive_ns)
            && self.facts.iter().any(|fact| {
                matches!(fact, Fact::PublicObservation(observation)
                    if observation.stream == PublicStream::AggregateTrade
                        && !observation.historical
                        && observation.sampled_receive_ns == Some(self.receive_ns))
            })
    }

    pub fn joint_observation_identity(&self) -> crate::joint::belief_qvi::ObservationIdentity {
        crate::joint::belief_qvi::ObservationIdentity {
            source: format!("{}/{}", self.run_id, self.source),
            epoch: self.epoch,
            sequence: self.sequence,
            receive_ns: self.receive_ns,
            evidence_sha256: self.evidence_hash.clone(),
        }
    }

    /// Derive private execution from canonical facts against the order
    /// generations visible before applying the packet.
    pub fn joint_private_observation(
        &self,
        state: &crate::engine::State,
    ) -> Result<Option<crate::joint::belief_qvi::JointObservation>> {
        use crate::engine::ReceiptOutcome;
        use crate::joint::belief_qvi::{
            CommandCompletionKind, DeliveredCommandCompletion, DeliveredFillLeg, JointObservation,
        };
        let legs = self
            .facts
            .iter()
            .filter_map(|fact| match fact {
                Fact::Fill { order_id, trade } => Some((order_id, trade)),
                _ => None,
            })
            .map(|(id, trade)| {
                let order = state
                    .orders
                    .get(id)
                    .ok_or("delivered fill lacks stable canonical order")?;
                Ok(DeliveredFillLeg {
                    order: crate::joint::market::OrderKey {
                        id: *id,
                        generation: order.generation,
                    },
                    trade_id: trade.id,
                    quantity_atoms: trade.quantity,
                    price_atoms: trade.price,
                    fee_atoms: trade.fee,
                    fee_residual: trade.fee_residual,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let completions = self
            .facts
            .iter()
            .filter_map(|fact| {
                let Fact::OrderTerminal {
                    order,
                    total,
                    filled,
                    status,
                    receipt,
                } = fact
                else {
                    return None;
                };
                let amend_cancelled = receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.outcome == ReceiptOutcome::AmendCancelled);
                if amend_cancelled {
                    // The outcome is correlated to the old target, never the
                    // amendment's uninstalled result generation. The model
                    // supplies the observation label; does not infer a generic ACK.
                    let Some(artifact) = &state.continuous else {
                        return Some(Err("amend cancellation lacks a joint release".into()));
                    };
                    let labels: std::collections::BTreeSet<_> = artifact.joint.law.events
                        .iter()
                        .filter_map(|event| event.completion.as_ref())
                        .filter(|completion| {
                            matches!(completion.kind, CommandCompletionKind::AmendCancelled)
                        })
                        .map(|completion| completion.label.as_str())
                        .collect();
                    if labels.len() != 1 {
                        return Some(Err(
                            "amend cancellation lacks a unique released completion label".into(),
                        ));
                    }
                    return Some(Ok(DeliveredCommandCompletion {
                        order: order.clone(),
                        label: (*labels.first().expect("one completion label")).to_owned(),
                        total_atoms: *total,
                        filled_atoms: *filled,
                    }));
                }
                state
                    .orders
                    .get(&order.id)
                    .filter(|managed| managed.reduce_only)
                    .map(|_| {
                        Ok(DeliveredCommandCompletion {
                            order: order.clone(),
                            label: status.clone(),
                            total_atoms: *total,
                            filled_atoms: *filled,
                        })
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        if legs.is_empty() && completions.is_empty() {
            return Ok(None);
        }
        let identity = self.joint_observation_identity();
        Ok(Some(match self.source.as_str() {
            "private/history" | "private/order-query" => JointObservation::Reconciliation {
                identity, legs, completions,
            },
            _ => JointObservation::Private { identity, legs, completions },
        }))
    }

    pub(crate) fn validate_joint_execution_receipt(
        &self,
        state: &crate::engine::State,
        observation: &crate::joint::belief_qvi::JointObservation,
    ) -> Result<()> {
        use crate::joint::belief_qvi::JointObservation::{Private, Reconciliation};
        match (self.joint_private_observation(state)?, observation) {
            (
                Some(Private { legs, completions, .. }),
                Private { legs: reported_legs, completions: reported_completions, .. },
            ) | (
                Some(Reconciliation { legs, completions, .. }),
                Reconciliation { legs: reported_legs, completions: reported_completions, .. },
            ) if &legs == reported_legs && &completions == reported_completions => Ok(()),
            (None, Private { .. } | Reconciliation { .. }) | (Some(_), _) => {
                Err("joint execution receipt differs from canonical frame facts".into())
            }
            (None, _) => Ok(()),
        }
    }

    pub(crate) fn validate_joint_public_receipt(
        &self,
        observation: &crate::joint::belief_qvi::JointObservation,
    ) -> Result<()> {
        use crate::joint::belief_qvi::JointObservation;
        let reported = match observation {
            JointObservation::Public { trade, .. } => Some(trade),
            _ => None,
        };
        if reported != self.joint_aggregate_trade()? {
            return Err("joint receipt differs from canonical aggregate trade".into());
        }
        Ok(())
    }

    pub fn validate(&self, maximum_facts: usize) -> Result<()> {
        self.identity.validate()?;
        if self.run_id.is_empty()
            || self.source.is_empty()
            || self.epoch == 0
            || self.sequence == 0
            || self.evidence_hash.len() != 64
            || !self.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.facts.len() > maximum_facts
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
        if let Some(d) = &self.delivered
            && (d.received_ns != self.receive_ns || !d.time.is_finite() || d.time < 0.0)
        {
            return Err("frame delivery clock mismatch".into());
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
