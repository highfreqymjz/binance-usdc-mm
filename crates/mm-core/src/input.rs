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
    /// 本地墙钟时间（ns），用于延迟审计。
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
            Fact::BookSnapshot(value) => value.receive_ns != self.receive_ns,
            Fact::BookDelta(value) => value.receive_ns != self.receive_ns,
            _ => false,
        }) {
            return Err("market fact receive timestamp differs from frame".into());
        }
        Ok(())
    }
}
