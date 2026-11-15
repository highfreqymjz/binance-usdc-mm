//! Normalized causal input to the shared kernel. Venue wire parsers live outside
//! this boundary. Frames preserve source order and evidence identities in WAL.
use crate::{
    Result,
    engine::{AccountHealth, Receipt},
    facts,
    joint::{belief_qvi::Propagation, control::Delivered, controller::Identity},
    ledger::Trade,
    request_budget,
};
use serde::{Deserialize, Serialize};
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Fact {
    /// Source identity for the batch; original bytes remain in the evidence WAL.
    PublicObservation(PublicObservation),
    FundingForecast(facts::FundingForecast),
    OfficialMark(facts::OfficialMark),
    ReferencePrice(facts::OfficialMark),
    PublicTrade(facts::PublicTrade),
    Ticker(facts::Ticker),
    BookSnapshot(facts::Snapshot),
    BookDelta(facts::Delta),
    BookInvalid(String),
    Fill {
        order_id: u64,
        trade: Trade,
    },
    Receipt(Receipt),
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublicCursor {
    pub epoch: u64,
    pub last_receive_ns: u64,
    pub native_sequence: Option<u64>,
    pub last: Option<PublicObservation>,
    pub gap: Option<String>,
    pub recent: std::collections::BTreeMap<String, String>,
    pub order: std::collections::VecDeque<String>,
}
pub const PUBLIC_IDENTITY_WINDOW: usize = 256;
impl PublicCursor {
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
    pub fn observe(&mut self, observation: &PublicObservation, receive_ns: u64) -> Result<()> {
        if self.duplicate(observation)? {
            return Ok(());
        }
        if observation.epoch < self.epoch || receive_ns < self.last_receive_ns {
            return Err("backward public source epoch/availability time".into());
        }
        if observation.stream != PublicStream::DepthSnapshot
            && self
                .native_sequence
                .zip(observation.native_sequence)
                .is_some_and(|(old, new)| new <= old)
            && !matches!(&self.last, Some(last) if last.stream == PublicStream::DepthSnapshot && observation.stream == PublicStream::DepthDelta && observation.native_sequence == self.native_sequence)
        {
            return Err("old exchange event outside retained identity window".into());
        }
        if observation.stream == PublicStream::AggregateTrade
            && self
                .native_sequence
                .zip(observation.native_sequence)
                .is_some_and(|(old, new)| old.checked_add(1) != Some(new))
        {
            self.gap = Some("aggregate trade identity gap: history incomplete".into());
        }
        if self.epoch == 0 {
            self.gap = Some("initial source history is not certified".into());
        }
        if self.epoch != 0 && observation.epoch != self.epoch {
            self.gap = Some("new connection epoch: missing history not identified".into());
        }
        if observation.stream == PublicStream::DepthSnapshot {
            self.gap = Some("snapshot awaits a verified stream bridge".into());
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
                    self.gap = (!bridge).then(|| "snapshot bridge missing".into());
                }
                Some(last) if last.epoch == observation.epoch => {
                    if observation.native_parent != self.native_sequence {
                        self.gap = Some("depth parent sequence gap".into());
                    }
                }
                _ => self.gap = Some("depth snapshot required".into()),
            }
        }
        self.epoch = observation.epoch;
        self.last_receive_ns = receive_ns;
        self.native_sequence = observation.native_sequence.or(self.native_sequence);
        self.last = Some(observation.clone());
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContinuousObservation {
    pub flow_id: String,
    pub label: Option<String>,
    pub options: Propagation,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    /// 本地唯一运行 ID，与采集该帧的 session/工具实例绑定，防止跨实例混淆。
    pub run_id: String,
    pub identity: Identity,
    pub source: String,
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
    pub continuous: Option<ContinuousObservation>,
}
impl Frame {
    pub fn validate(&self, maximum_facts: usize) -> Result<()> {
        self.identity.validate()?;
        if self.run_id.is_empty()
            || self.source.is_empty()
            || self.sequence == 0
            || self.evidence_hash.len() != 64
            || !self.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.facts.len() > maximum_facts
            || self.continuous.is_some() && self.delivered.is_none()
        {
            return Err("invalid normalized evidence frame".into());
        }
        let mut provenance = false;
        for fact in &self.facts {
            if let Fact::PublicObservation(observation) = fact {
                if provenance {
                    return Err("multiple public source identities in one frame".into());
                }
                observation.validate(self)?;
                provenance = true;
            }
        }
        if let Some(d) = &self.delivered
            && !crate::engine::same_instant(d.time, self.receive_ns)
        {
            return Err("frame delivery clock mismatch".into());
        }
        if self.facts.iter().any(|fact| match fact {
            Fact::OfficialMark(value) | Fact::ReferencePrice(value) => {
                value.receive_ns != self.receive_ns
            }
            Fact::PublicTrade(value) => value.receive_ns != self.receive_ns,
            Fact::Ticker(value) => value.receive_ns != self.receive_ns,
            Fact::FundingForecast(value) => value.receive_ns != self.receive_ns,
            Fact::BookSnapshot(value) => value.receive_ns != self.receive_ns,
            Fact::BookDelta(value) => value.receive_ns != self.receive_ns,
            _ => false,
        }) {
            return Err("market fact receive timestamp differs from frame".into());
        }
        Ok(())
    }
}
