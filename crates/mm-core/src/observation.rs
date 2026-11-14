//! Quantized content of one received batch (audit A5).
//!
//! The legacy batch signature ([`crate::contracts::batch_signature`]) names
//! only the fact types a batch carried ("book_delta+trade"), so two batches
//! of the same types but very different size reach the model as the same
//! observation. A released [`Schema`] adds the quantized content of the
//! batch to its signature:
//!
//! - `tb` / `ts`: public trades by aggressor side (buy / sell): the furthest
//!   price relative to the best quote they hit, before the batch (`in` inside
//!   the spread, `at` the best quote, `thru` beyond it, `nb` no usable book),
//!   and the bin of the summed traded lots;
//! - `fb` / `fs`: own fills by own side, bin of the summed lots;
//! - `imb`: bin of the top-of-book imbalance (bid − ask) / (bid + ask) of the
//!   book before the batch (`na` without a usable book);
//! - `qb` / `qa`: the best-priced live own order on the bid / ask: its
//!   distance in ticks behind the best quote (`o0`, `o1`, `o2`, `o3+`), and the
//!   bin of an upper bound of the visible quantity ahead of it: the depth at
//!   its price minus its own unfilled quantity. Visible depth cannot say where
//!   in the level the order sits, so the whole level counts as ahead (the
//!   conservative side: fills are not overstated). `-` when there is none;
//! - `xdev`: the reference instrument's mid (`State::external_quote`, the
//!   read-only reference stream of `reference_symbol`, for example the same
//!   asset's USDT perpetual) minus this venue's mid, in ticks, for a lead
//!   signal. `xdev=na` (missing, never zero) without a usable book, without
//!   a reference quote, after its stream was lost, or when the quote is older
//!   than `external_maximum_age_ms` at the batch.
//!
//! The content is computed from the canonical state BEFORE the batch is
//! applied (the book the trades hit, the queue the order was in) and the
//! batch's own facts. The same function runs online in the session and
//! offline in the training exporter, so the labels of a recording are the
//! ones the live session would have produced.
//!
//! A label is still a finite name: the release maps every complete
//! quantized signature it supports to a label of its observation law
//! (`batch_labels`); an unlisted one is refused, as before. Finer bins mean
//! more labels to release and more data per label to fit.
use crate::{Result, engine::State, input::Fact};
use serde::{Deserialize, Serialize};

/// Released quantization. An empty edge list leaves that token out of the
/// signature. Edges are ascending; the bin of `x` is the number of edges
/// `<= x`, so `n` edges give bins `0..=n`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schema {
    pub version: String,
    #[serde(default)]
    pub trade_lots: Vec<i64>,
    #[serde(default)]
    pub fill_lots: Vec<i64>,
    #[serde(default)]
    pub queue_lots: Vec<i64>,
    #[serde(default)]
    pub imbalance: Vec<f64>,
    /// Present: the `xdev` token is emitted. Absent: no token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_deviation_ticks: Option<Vec<f64>>,
    /// Oldest reference quote `xdev` is computed from, at the batch; an
    /// older one gives `xdev=na`. Default [`DEFAULT_EXTERNAL_MAXIMUM_AGE_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_maximum_age_ms: Option<u64>,
}
/// Default oldest reference quote `xdev` uses: one second.
pub const DEFAULT_EXTERNAL_MAXIMUM_AGE_MS: u64 = 1_000;

/// Trades or fills of one side in one batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Flow {
    pub lots: i64,
    /// Furthest price relative to the hit quote: 0 inside, 1 at, 2 through;
    /// None without a usable book (fills: not computed).
    pub position: Option<u8>,
}
/// Best-priced live own order of one side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Queue {
    /// Ticks behind the best quote of its side (0 at the best).
    pub offset_ticks: i64,
    pub depth_lots: i64,
    /// Upper bound: depth at the order's price minus its own unfilled lots.
    pub ahead_lots: i64,
}
/// Unquantized content: what a training record keeps besides its label.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Content {
    /// The legacy fact-type signature.
    pub kinds: String,
    /// Index 0 buy aggressor, 1 sell aggressor.
    pub trades: [Option<Flow>; 2],
    /// Index 0 own buys, 1 own sells.
    pub fills: [Option<Flow>; 2],
    pub imbalance: Option<f64>,
    /// Index 0 bid, 1 ask.
    pub queue: [Option<Queue>; 2],
    /// Reference mid minus this venue's mid, in ticks; None without a
    /// usable book or a reference quote.
    pub external_deviation_ticks: Option<f64>,
    /// Age of that reference quote at the batch (ns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_age_ns: Option<u64>,
}

fn side_index(side: i64) -> Result<usize> {
    match side {
        1 => Ok(0),
        -1 => Ok(1),
        _ => Err("invalid side in batch content".into()),
    }
}

/// Content of `facts` received on top of `before`.
pub fn content(before: &State, facts: &[Fact]) -> Result<Content> {
    let units = before.config.contract.units();
    let (tick, lot) = (units.tick, units.lot);
    let usable = before.book.invalid.is_none() && before.book.coverage.is_some();
    let best_bid = usable
        .then(|| before.book.bids.last_key_value().map(|(p, q)| (*p, *q)))
        .flatten();
    let best_ask = usable
        .then(|| before.book.asks.first_key_value().map(|(p, q)| (*p, *q)))
        .flatten();
    let mut trades: [Option<Flow>; 2] = [None, None];
    let mut fills: [Option<Flow>; 2] = [None, None];
    for fact in facts {
        match fact {
            Fact::PublicTrade(t) => {
                let i = side_index(i64::from(t.side))?;
                let position = match (i, best_bid, best_ask) {
                    (0, _, Some((ask, _))) => Some(match t.price.cmp(&ask) {
                        std::cmp::Ordering::Less => 0,
                        std::cmp::Ordering::Equal => 1,
                        std::cmp::Ordering::Greater => 2,
                    }),
                    (1, Some((bid, _)), _) => Some(match t.price.cmp(&bid) {
                        std::cmp::Ordering::Greater => 0,
                        std::cmp::Ordering::Equal => 1,
                        std::cmp::Ordering::Less => 2,
                    }),
                    _ => None,
                };
                if t.quantity <= 0 || t.quantity % lot != 0 {
                    return Err("nonintegral public trade quantity".into());
                }
                let entry = trades[i].get_or_insert(Flow { lots: 0, position });
                entry.lots = entry
                    .lots
                    .checked_add(t.quantity / lot)
                    .ok_or("trade volume overflow")?;
                entry.position = match (entry.position, position) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            }
            Fact::Fill { trade, .. } => {
                let i = side_index(trade.side)?;
                if trade.quantity <= 0 || trade.quantity % lot != 0 {
                    return Err("nonintegral fill quantity".into());
                }
                let entry = fills[i].get_or_insert(Flow {
                    lots: 0,
                    position: None,
                });
                entry.lots = entry
                    .lots
                    .checked_add(trade.quantity / lot)
                    .ok_or("fill volume overflow")?;
            }
            _ => {}
        }
    }
    let imbalance = match (best_bid, best_ask) {
        (Some((_, b)), Some((_, a))) if a + b > 0 => Some((b - a) as f64 / (b + a) as f64),
        _ => None,
    };
    let mut queue: [Option<Queue>; 2] = [None, None];
    for o in before.orders.values() {
        if o.order.terminal || o.order.total <= o.order.filled {
            continue;
        }
        let i = side_index(o.order.side)?;
        let (best, book) = if i == 0 {
            (best_bid, &before.book.bids)
        } else {
            (best_ask, &before.book.asks)
        };
        let Some((best, _)) = best else { continue };
        let offset_ticks = if i == 0 {
            best - o.price
        } else {
            o.price - best
        } / tick;
        let depth_lots = book.get(&o.price).copied().unwrap_or(0) / lot;
        let own = (o.order.total - o.order.filled) / lot;
        let candidate = Queue {
            offset_ticks,
            depth_lots,
            ahead_lots: (depth_lots - own).max(0),
        };
        if queue[i]
            .as_ref()
            .is_none_or(|q| candidate.offset_ticks < q.offset_ticks)
        {
            queue[i] = Some(candidate);
        }
    }
    // The batch's time: the latest receive time it carries, else the
    // kernel clock before it.
    let batch_ns = facts
        .iter()
        .filter_map(|f| match f {
            Fact::PublicTrade(t) => Some(t.receive_ns),
            Fact::Ticker(t) => Some(t.receive_ns),
            Fact::OfficialMark(m) | Fact::ReferencePrice(m) => Some(m.receive_ns),
            Fact::BookSnapshot(b) => Some(b.receive_ns),
            Fact::BookDelta(d) => Some(d.receive_ns),
            Fact::ExternalQuote(q) => Some(q.receive_ns),
            _ => None,
        })
        .max()
        .unwrap_or(before.clock_ns)
        .max(before.clock_ns);
    let (external_deviation_ticks, external_age_ns) =
        match (&before.external_quote, best_bid, best_ask) {
            (Some(q), Some((bid, _)), Some((ask, _))) => (
                Some(((q.bid + q.ask) as f64 - (bid + ask) as f64) / 2.0 / tick as f64),
                Some(batch_ns.saturating_sub(q.receive_ns)),
            ),
            _ => (None, None),
        };
    Ok(Content {
        kinds: crate::contracts::batch_signature(facts),
        trades,
        fills,
        imbalance,
        queue,
        external_deviation_ticks,
        external_age_ns,
    })
}

fn bin<T: PartialOrd>(edges: &[T], x: &T) -> usize {
    edges.iter().take_while(|e| *e <= x).count()
}

impl Schema {
    pub fn validate(&self) -> Result<()> {
        let ascending_i = |v: &[i64]| v.windows(2).all(|w| w[0] < w[1]);
        let ascending_f =
            |v: &[f64]| v.iter().all(|x| x.is_finite()) && v.windows(2).all(|w| w[0] < w[1]);
        if self.version.is_empty()
            || !ascending_i(&self.trade_lots)
            || !ascending_i(&self.fill_lots)
            || !ascending_i(&self.queue_lots)
            || !ascending_f(&self.imbalance)
            || self.imbalance.iter().any(|e| *e <= -1.0 || *e >= 1.0)
            || self
                .external_deviation_ticks
                .as_ref()
                .is_some_and(|v| !ascending_f(v))
        {
            return Err("invalid observation quantization schema".into());
        }
        Ok(())
    }
    /// Bin of a traded quantity in lots.
    pub fn trade_bin(&self, lots: i64) -> usize {
        bin(&self.trade_lots, &lots)
    }
    /// Quantized signature of `content`: the legacy fact types, then `|` and
    /// the tokens this schema declares, in a fixed order.
    pub fn signature(&self, c: &Content) -> String {
        let mut tokens = Vec::new();
        let position = |p: Option<u8>| match p {
            Some(0) => "in",
            Some(1) => "at",
            Some(_) => "thru",
            None => "nb",
        };
        if !self.trade_lots.is_empty() {
            for (name, flow) in ["tb", "ts"].iter().zip(&c.trades) {
                if let Some(f) = flow {
                    tokens.push(format!(
                        "{name}={}:v{}",
                        position(f.position),
                        bin(&self.trade_lots, &f.lots)
                    ));
                }
            }
        }
        if !self.fill_lots.is_empty() {
            for (name, flow) in ["fb", "fs"].iter().zip(&c.fills) {
                if let Some(f) = flow {
                    tokens.push(format!("{name}=v{}", bin(&self.fill_lots, &f.lots)));
                }
            }
        }
        if !self.imbalance.is_empty() {
            tokens.push(match c.imbalance {
                Some(x) => format!("imb={}", bin(&self.imbalance, &x)),
                None => "imb=na".into(),
            });
        }
        if !self.queue_lots.is_empty() {
            for (name, q) in ["qb", "qa"].iter().zip(&c.queue) {
                tokens.push(match q {
                    Some(q) => format!(
                        "{name}=o{}:a{}",
                        if q.offset_ticks >= 3 {
                            "3+".to_string()
                        } else {
                            q.offset_ticks.max(0).to_string()
                        },
                        bin(&self.queue_lots, &q.ahead_lots)
                    ),
                    None => format!("{name}=-"),
                });
            }
        }
        if let Some(edges) = &self.external_deviation_ticks {
            let bound_ns = self
                .external_maximum_age_ms
                .unwrap_or(DEFAULT_EXTERNAL_MAXIMUM_AGE_MS)
                .saturating_mul(1_000_000);
            tokens.push(match (c.external_deviation_ticks, c.external_age_ns) {
                (Some(x), Some(age)) if age <= bound_ns => format!("xdev={}", bin(edges, &x)),
                _ => "xdev=na".into(),
            });
        }
        if tokens.is_empty() {
            c.kinds.clone()
        } else {
            format!("{}|{}", c.kinds, tokens.join(","))
        }
    }
}

/// The signature the released observation law is keyed by: the legacy
/// fact-type signature without a schema, the quantized one with it.
pub fn batch_signature(before: &State, facts: &[Fact], schema: Option<&Schema>) -> Result<String> {
    match schema {
        None => Ok(crate::contracts::batch_signature(facts)),
        Some(schema) => Ok(schema.signature(&content(before, facts)?)),
    }
}

/// The fact-type part of a (possibly quantized) signature.
pub fn kinds(signature: &str) -> &str {
    signature.split('|').next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engine::{Config, ManagedOrder},
        facts::{Coverage, PublicTrade},
        orders::Order,
    };

    fn state() -> State {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let mut state = State::new(config).unwrap();
        // tick 5, lot 1: bid 99.0 x 4 lots, 98.5 x 7; ask 101.0 x 1.
        state.book.bids.insert(990, 4);
        state.book.bids.insert(985, 7);
        state.book.asks.insert(1010, 1);
        state.book.coverage = Some(Coverage {
            bid_floor: 900,
            ask_ceiling: 1100,
        });
        state.book.invalid = None;
        state
    }
    fn trade(side: i8, price: i64, quantity: i64) -> Fact {
        Fact::PublicTrade(PublicTrade {
            trade_id: 1,
            side,
            price,
            quantity,
            receive_ns: 1,
        })
    }
    fn full() -> Schema {
        Schema {
            version: "t".into(),
            trade_lots: vec![2, 10],
            fill_lots: vec![2],
            queue_lots: vec![1, 5],
            imbalance: vec![-0.5, 0.5],
            external_deviation_ticks: Some(vec![-1.0, 1.0]),
            external_maximum_age_ms: None,
        }
    }

    #[test]
    fn volume_side_and_price_position_enter_the_signature() {
        let s = state();
        let schema = full();
        let small = schema.signature(&content(&s, &[trade(1, 1010, 1)]).unwrap());
        let large =
            schema.signature(&content(&s, &[trade(1, 1010, 1), trade(1, 1015, 12)]).unwrap());
        assert_eq!(small, "trade|tb=at:v0,imb=2,qb=-,qa=-,xdev=na");
        // Summed volume 13 lots, furthest print beyond the ask.
        assert_eq!(large, "trade+trade|tb=thru:v2,imb=2,qb=-,qa=-,xdev=na");
        let sell = schema.signature(&content(&s, &[trade(-1, 990, 3)]).unwrap());
        assert_eq!(sell, "trade|ts=at:v1,imb=2,qb=-,qa=-,xdev=na");
        // The legacy signature cannot tell them apart.
        assert_eq!(
            crate::contracts::batch_signature(&[trade(1, 1010, 1)]),
            crate::contracts::batch_signature(&[trade(1, 1010, 12)])
        );
    }

    #[test]
    fn own_queue_is_an_upper_bound_of_the_visible_level_ahead() {
        let mut s = state();
        let mut order = Order::new(1, 2).unwrap();
        order.pending = crate::orders::Pending::None;
        s.orders.insert(
            7,
            ManagedOrder {
                order,
                generation: 1,
                price: 985,
                reduce_only: false,
            },
        );
        let c = content(&s, &[]).unwrap();
        // One tick behind the best bid; level 7 lots, 2 of them ours.
        assert_eq!(
            c.queue[0],
            Some(Queue {
                offset_ticks: 1,
                depth_lots: 7,
                ahead_lots: 5
            })
        );
        assert_eq!(full().signature(&c), "|imb=2,qb=o1:a2,qa=-,xdev=na");
    }

    #[test]
    fn a_missing_book_or_external_source_is_explicit_not_zero() {
        let mut s = state();
        s.book.invalid = Some("gap".into());
        let c = content(&s, &[trade(1, 1010, 1)]).unwrap();
        assert_eq!(c.imbalance, None);
        assert_eq!(c.external_deviation_ticks, None);
        assert_eq!(
            full().signature(&c),
            "trade|tb=nb:v0,imb=na,qb=-,qa=-,xdev=na"
        );
        let mut bad = full();
        bad.trade_lots = vec![3, 2];
        assert!(bad.validate().is_err());
    }

    /// `xdev`: the reference instrument's mid minus this venue's mid, in
    /// ticks, binned; `na` without a reference quote, with a quote older than
    /// the schema's bound at the batch, and after the stream was lost.
    #[test]
    fn xdev_bins_the_reference_deviation_and_is_unknown_when_stale_or_lost() {
        let schema = full();
        let mut s = state();
        let at = |s: &State, receive_ns: u64| {
            let mut t = trade(1, 1010, 1);
            if let Fact::PublicTrade(p) = &mut t {
                p.receive_ns = receive_ns;
            }
            schema.signature(&content(s, &[t]).unwrap())
        };
        assert!(at(&s, 1).ends_with("xdev=na"), "{}", at(&s, 1));
        // Reference mid 102.5, venue mid 100.0: +25 atoms, 5 ticks of 5.
        s.external_quote = Some(crate::facts::ExternalQuote {
            symbol: "BTCUSDT".into(),
            bid: 1020,
            ask: 1030,
            receive_ns: 1,
        });
        let c = content(&s, &[trade(1, 1010, 1)]).unwrap();
        assert_eq!(c.external_deviation_ticks, Some(5.0));
        assert!(at(&s, 2).ends_with("xdev=2"), "{}", at(&s, 2));
        // Older than the default one-second bound at the batch: unknown.
        assert!(at(&s, 1 + 1_000_000_001).ends_with("xdev=na"));
        let tight = Schema {
            external_maximum_age_ms: Some(0),
            ..full()
        };
        let mut later = trade(1, 1010, 1);
        if let Fact::PublicTrade(p) = &mut later {
            p.receive_ns = 2;
        }
        assert!(
            tight
                .signature(&content(&s, &[later]).unwrap())
                .ends_with("xdev=na")
        );
    }
}
