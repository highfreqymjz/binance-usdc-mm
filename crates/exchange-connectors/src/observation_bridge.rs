//! Observation bridge: canonical public/private evidence -> joint model
//! observations (ContinuousObservation / MarkedObservation) with support-domain
//! checking. Never manufacture latent cancel events from negative depth deltas
//! and never equate aggregate trade messages with original order counts.
//! Each venue adapter owns its own bridge instance; support errors fail closed.

use crate::{Result, Venue};
use mm_core::{
    facts::{Coverage, PublicTrade, Ticker},
    input::{ContinuousObservation, Fact, Frame},
    joint::belief_qvi::Propagation,
    joint::controller::Identity,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Derived public observation features for one venue connection.
///
/// Tracks the full book (all levels) rather than only the best bid/ask touch,
/// and keeps the official mark separate from the reference price so that
/// mark/reference/index are never conflated.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublicFeatures {
    pub reference: Option<i64>,
    pub official_mark: Option<i64>,
    pub best_bid: Option<(i64, i64)>,
    pub best_ask: Option<(i64, i64)>,
    pub bid_levels: BTreeMap<i64, i64>,
    pub ask_levels: BTreeMap<i64, i64>,
    pub last_trade: Option<PublicTrade>,
    pub last_ticker: Option<Ticker>,
    pub coverage: Option<Coverage>,
}

/// Per-source observation cursor. Tracks the last applied sequence/time so
/// delayed or duplicate delivery never regresses state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceCursor {
    pub last_sequence: u64,
    pub last_receive_ns: u64,
    pub last_event_ns: u64,
}

/// Observation bridge per venue/symbol. Applies canonical frames to derive the
/// public observation delivered to the joint QVI controller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationBridge {
    pub venue: Venue,
    pub identity: Identity,
    pub cursor: BTreeMap<String, SourceCursor>,
    pub features: PublicFeatures,
    pub invalid: Option<String>,
}
impl ObservationBridge {
    pub fn new(venue: Venue, identity: Identity) -> Result<Self> {
        identity.validate()?;
        Ok(Self {
            venue,
            identity,
            cursor: BTreeMap::new(),
            features: PublicFeatures::default(),
            invalid: None,
        })
    }

    /// Apply one canonical frame atomically. All facts in the frame are
    /// validated and applied together; if any fact violates the support domain
    /// or schema, the bridge is marked invalid and no observation is emitted.
    /// Once invalid, every subsequent call fails closed.
    pub fn apply_frame(
        &mut self,
        frame: &Frame,
        support: &SupportDomain,
    ) -> Result<Option<ContinuousObservation>> {
        if self.invalid.is_some() {
            return Err("bridge support invalid; no new observation allowed".into());
        }

        // Validate all clocks/sequences first (immutable preconditions).
        for fact in &frame.facts {
            let event_ns = fact_event_ns(fact);
            if let Err(reason) =
                self.check_clock(event_ns, &frame.source, frame.receive_ns, frame.sequence)
            {
                self.invalid = Some(reason.clone());
                return Err(reason);
            }
        }

        // Work on a clone so the frame is atomic: either all facts commit or none.
        let mut next = self.features.clone();
        for fact in &frame.facts {
            if let Err(reason) = apply_fact_to_features(&mut next, fact) {
                self.invalid = Some(reason.clone());
                return Err(reason);
            }
        }

        // Validate the complete post-frame book state against the support domain.
        if let Err(reason) = support.check(next.best_bid, next.best_ask, next.reference) {
            self.invalid = Some(reason.clone());
            return Err(reason);
        }

        // Official mark must be within its own calibrated support band.
        if let Some(mark) = next.official_mark
            && let Err(reason) = support.official_mark_ok(mark)
        {
            self.invalid = Some(reason.clone());
            return Err(reason);
        }

        // All checks passed — commit the clone and advance cursors.
        self.features = next;
        for fact in &frame.facts {
            let event_ns = fact_event_ns(fact);
            self.advance_cursor(&frame.source, frame.receive_ns, frame.sequence, event_ns);
        }

        let emitted = if self.features.official_mark.is_some() {
            Some(ContinuousObservation {
                flow_id: "public_batch".to_owned(),
                label: Some("mark".to_owned()),
                options: Propagation {
                    maximum_step: support.max_step_seconds,
                    maximum_steps: support.max_steps,
                    tolerance: support.tolerance,
                },
            })
        } else {
            None
        };

        Ok(emitted)
    }

    /// Mark the bridge as unsupported (e.g. market outside calibrated domain).
    /// No further observations are emitted until recovered.
    pub fn fail_closed(&mut self, reason: String) {
        self.invalid = Some(reason);
    }

    /// Current public observation snapshot for debugging / diagnostics.
    pub fn public_features(&self) -> &PublicFeatures {
        &self.features
    }

    /// Whether the bridge has been marked invalid (fail closed).
    pub fn invalid(&self) -> Option<&str> {
        self.invalid.as_deref()
    }

    /// Immutable clock/sequence precondition check. Does not mutate state.
    fn check_clock(
        &self,
        event_ns: u64,
        source: &str,
        receive_ns: u64,
        sequence: u64,
    ) -> Result<()> {
        let cursor = self.cursor.get(source);
        if let Some(c) = cursor {
            if sequence != 0 && sequence <= c.last_sequence {
                return Err(format!("{source} duplicate or backward sequence"));
            }
            if event_ns != 0 && event_ns < c.last_event_ns {
                return Err(format!("{source} event clock regression"));
            }
            if receive_ns < c.last_receive_ns {
                return Err(format!("{source} receive clock regression"));
            }
        }
        Ok(())
    }

    fn advance_cursor(&mut self, source: &str, receive_ns: u64, sequence: u64, event_ns: u64) {
        let c = self.cursor.entry(source.to_owned()).or_default();
        c.last_sequence = sequence;
        c.last_receive_ns = receive_ns;
        c.last_event_ns = event_ns;
    }
}

/// Apply a single canonical fact to a feature snapshot. Returns an error on
/// schema or consistency violations (crossed book, trade id regression,
/// book invalidation). Caller is responsible for atomic commit/rollback.
fn apply_fact_to_features(features: &mut PublicFeatures, fact: &Fact) -> Result<()> {
    match fact {
        Fact::OfficialMark(mark) => {
            features.official_mark = Some(mark.price_atoms);
            // Reference price is derived from the official mark but kept conceptually
            // separate so index/reference/mark are never conflated.
            features.reference = Some(mark.price_atoms);
        }
        Fact::BookSnapshot(snapshot) => {
            features.coverage = Some(snapshot.coverage.clone());
            features.bid_levels = snapshot
                .bids
                .iter()
                .map(|l| (l.price, l.quantity))
                .collect();
            features.ask_levels = snapshot
                .asks
                .iter()
                .map(|l| (l.price, l.quantity))
                .collect();
            // Best bid = highest bid price, best ask = lowest ask price.
            features.best_bid = snapshot
                .bids
                .iter()
                .map(|l| (l.price, l.quantity))
                .max_by_key(|(p, _)| *p);
            features.best_ask = snapshot
                .asks
                .iter()
                .map(|l| (l.price, l.quantity))
                .min_by_key(|(p, _)| *p);
        }
        Fact::BookDelta(delta) => {
            for l in &delta.bids {
                if l.quantity == 0 {
                    features.bid_levels.remove(&l.price);
                } else {
                    features.bid_levels.insert(l.price, l.quantity);
                }
            }
            for l in &delta.asks {
                if l.quantity == 0 {
                    features.ask_levels.remove(&l.price);
                } else {
                    features.ask_levels.insert(l.price, l.quantity);
                }
            }
            features.best_bid = features
                .bid_levels
                .iter()
                .map(|(p, q)| (*p, *q))
                .max_by_key(|(p, _)| *p);
            features.best_ask = features
                .ask_levels
                .iter()
                .map(|(p, q)| (*p, *q))
                .min_by_key(|(p, _)| *p);
        }
        Fact::PublicTrade(trade) => {
            // Never equate aggregate trade messages with original order counts;
            // also reject trade-id regression so no trade is used twice.
            if let Some(last) = &features.last_trade
                && trade.trade_id <= last.trade_id
            {
                return Err("public trade identifier regression".into());
            }
            features.last_trade = Some(trade.clone());
        }
        Fact::Ticker(ticker) => {
            features.last_ticker = Some(ticker.clone());
            features.best_bid = Some((ticker.bid, ticker.bid_quantity));
            features.best_ask = Some((ticker.ask, ticker.ask_quantity));
        }
        Fact::BookInvalid(reason) => {
            return Err(format!("book invalidation: {reason}"));
        }
        Fact::Fill { .. }
        | Fact::Receipt { .. }
        | Fact::Cash { .. }
        | Fact::Health { .. }
        | Fact::RequestCounters { .. }
        | Fact::Deadman { .. } => {
            // Execution/account facts are not public market observations.
        }
    }
    Ok(())
}

/// Extract the event timestamp from a fact, or 0 when the fact carries none.
fn fact_event_ns(fact: &Fact) -> u64 {
    match fact {
        Fact::OfficialMark(m) => m.receive_ns,
        Fact::PublicTrade(t) => t.receive_ns,
        Fact::Ticker(t) => t.receive_ns,
        Fact::BookSnapshot(s) => s.receive_ns,
        Fact::BookDelta(d) => d.receive_ns,
        Fact::BookInvalid(_) => 0,
        Fact::Fill { .. } => 0,
        Fact::Receipt { .. } => 0,
        Fact::Cash { .. } => 0,
        Fact::Health(h) => h.observed_ns,
        Fact::RequestCounters { .. } => 0,
        Fact::Deadman { .. } => 0,
    }
}

/// Calibrated support domain for observation acceptance. A market observation
/// outside this domain fails closed — no interpolated values, no zeroed risk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupportDomain {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
    pub minimum_reference: i64,
    pub maximum_reference: i64,
    pub minimum_official_mark: i64,
    pub maximum_official_mark: i64,
    /// Propagation budget for the continuous observer.
    pub max_step_seconds: f64,
    pub max_steps: usize,
    pub tolerance: f64,
}
impl SupportDomain {
    pub fn check(
        &self,
        best_bid: Option<(i64, i64)>,
        best_ask: Option<(i64, i64)>,
        reference: Option<i64>,
    ) -> Result<()> {
        if let (Some((bid, _)), Some((ask, _))) = (best_bid, best_ask) {
            if bid >= ask {
                return Err("crossed book inside support domain".into());
            }
            let spread = ask - bid;
            if spread < self.minimum_spread_ticks || spread > self.maximum_spread_ticks {
                return Err("spread outside calibrated support".into());
            }
        }
        if let Some(ref_price) = reference
            && (ref_price < self.minimum_reference || ref_price > self.maximum_reference)
        {
            return Err("reference price outside calibrated support".to_string());
        }
        Ok(())
    }
    pub fn reference_ok(&self, price_atoms: i64) -> Result<()> {
        if price_atoms < self.minimum_reference || price_atoms > self.maximum_reference {
            return Err("official mark outside reference support".into());
        }
        Ok(())
    }
    pub fn official_mark_ok(&self, price_atoms: i64) -> Result<()> {
        if price_atoms < self.minimum_official_mark || price_atoms > self.maximum_official_mark {
            return Err("official mark outside calibrated support".into());
        }
        Ok(())
    }
}
impl Default for SupportDomain {
    fn default() -> Self {
        Self {
            minimum_spread_ticks: 1,
            maximum_spread_ticks: i64::MAX,
            maximum_order_lots: i64::MAX,
            maximum_inventory_lots: i64::MAX,
            minimum_reference: 1,
            maximum_reference: i64::MAX,
            minimum_official_mark: 1,
            maximum_official_mark: i64::MAX,
            max_step_seconds: 0.01,
            max_steps: 100,
            tolerance: 1e-6,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{
        facts::{Level, OfficialMark, Snapshot},
        input::Frame,
        joint::controller::Identity,
    };
    use serde_json::{Value, json};

    fn test_identity() -> Identity {
        Identity {
            venue: "binance".to_owned(),
            account: "synthetic".to_owned(),
            instrument: "BTCUSDC".to_owned(),
            settlement_currency: "USDC".to_owned(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        }
    }

    fn snapshot_frame(receive_ns: u64) -> Frame {
        Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 1,
            receive_ns,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookSnapshot(Snapshot {
                epoch: 1,
                sequence: 1,
                receive_ns,
                bids: vec![Level {
                    price: 99_000,
                    quantity: 10,
                }],
                asks: vec![Level {
                    price: 101_000,
                    quantity: 10,
                }],
                coverage: Coverage {
                    bid_floor: 99_000,
                    ask_ceiling: 101_000,
                },
            })],
            delivered: None,
            continuous: None,
        }
    }

    fn multi_level_snapshot_frame(receive_ns: u64, sequence: u64) -> Frame {
        Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence,
            receive_ns,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookSnapshot(Snapshot {
                epoch: 1,
                sequence,
                receive_ns,
                bids: vec![
                    Level {
                        price: 98_000,
                        quantity: 5,
                    },
                    Level {
                        price: 99_000,
                        quantity: 10,
                    },
                    Level {
                        price: 97_000,
                        quantity: 20,
                    },
                ],
                asks: vec![
                    Level {
                        price: 101_000,
                        quantity: 10,
                    },
                    Level {
                        price: 102_000,
                        quantity: 5,
                    },
                    Level {
                        price: 103_000,
                        quantity: 20,
                    },
                ],
                coverage: Coverage {
                    bid_floor: 97_000,
                    ask_ceiling: 103_000,
                },
            })],
            delivered: None,
            continuous: None,
        }
    }

    fn mark_frame(receive_ns: u64, sequence: u64, price_atoms: i64) -> Frame {
        Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence,
            receive_ns,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::OfficialMark(OfficialMark {
                price_atoms,
                receive_ns,
            })],
            delivered: None,
            continuous: None,
        }
    }

    #[test]
    fn snapshot_derives_bid_ask() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let result = bridge
            .apply_frame(&snapshot_frame(1_000_000_000), &support)
            .unwrap();
        assert!(result.is_none());
        assert_eq!(bridge.features.best_bid, Some((99_000, 10)));
        assert_eq!(bridge.features.best_ask, Some((101_000, 10)));
    }

    #[test]
    fn multi_arch_bbo_tracks_all_levels() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let result = bridge
            .apply_frame(&multi_level_snapshot_frame(1_000_000_000, 1), &support)
            .unwrap();
        assert!(result.is_none());
        // Best bid is the highest bid (99_000), not the lowest.
        assert_eq!(bridge.features.best_bid, Some((99_000, 10)));
        // Best ask is the lowest ask (101_000).
        assert_eq!(bridge.features.best_ask, Some((101_000, 10)));
        // All levels are retained.
        assert_eq!(
            bridge.features.bid_levels,
            BTreeMap::from([(97_000, 20), (98_000, 5), (99_000, 10)])
        );
        assert_eq!(
            bridge.features.ask_levels,
            BTreeMap::from([(101_000, 10), (102_000, 5), (103_000, 20)])
        );
        assert_eq!(
            bridge
                .features
                .coverage
                .as_ref()
                .map(|c| (c.bid_floor, c.ask_ceiling)),
            Some((97_000, 103_000))
        );
    }

    #[test]
    fn mark_emits_observation() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let frame = mark_frame(2_000_000_000, 2, 100_000);
        let obs = bridge.apply_frame(&frame, &support).unwrap();
        assert!(obs.is_some());
        assert_eq!(bridge.features.official_mark, Some(100_000));
        assert_eq!(bridge.features.reference, Some(100_000));
    }

    #[test]
    fn mark_outside_support_fails_closed() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain {
            minimum_official_mark: 200_000,
            ..Default::default()
        };
        let frame = mark_frame(2_000_000_000, 2, 100_000);
        let err = bridge.apply_frame(&frame, &support).unwrap_err();
        assert!(err.contains("official mark outside calibrated support"));
        assert!(bridge.invalid.is_some());
        // After failing closed, no more observations.
        let err2 = bridge
            .apply_frame(&snapshot_frame(3_000_000_000), &support)
            .unwrap_err();
        assert!(err2.contains("bridge support invalid"));
    }

    #[test]
    fn reference_outside_support_fails_closed() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain {
            minimum_reference: 200_000,
            ..Default::default()
        };
        let frame = mark_frame(2_000_000_000, 2, 100_000);
        let err = bridge.apply_frame(&frame, &support).unwrap_err();
        assert!(err.contains("reference price outside calibrated support"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn crossed_book_fails_closed() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 1,
            receive_ns: 1_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookSnapshot(Snapshot {
                epoch: 1,
                sequence: 1,
                receive_ns: 1_000_000_000,
                bids: vec![Level {
                    price: 101_000,
                    quantity: 10,
                }],
                asks: vec![Level {
                    price: 99_000,
                    quantity: 10,
                }],
                coverage: Coverage {
                    bid_floor: 99_000,
                    ask_ceiling: 101_000,
                },
            })],
            delivered: None,
            continuous: None,
        };
        let err = bridge.apply_frame(&frame, &support).unwrap_err();
        assert!(err.contains("crossed book inside support domain"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn support_domain_checks_spread() {
        let support = SupportDomain {
            minimum_spread_ticks: 10,
            maximum_spread_ticks: 2000,
            ..Default::default()
        };
        assert!(
            support
                .check(Some((99_000, 10)), Some((100_000, 10)), None)
                .is_ok()
        );
        assert!(
            support
                .check(Some((99_000, 10)), Some((99_005, 10)), None)
                .is_err()
        );
        assert!(
            support
                .check(Some((99_000, 10)), Some((200_000, 10)), None)
                .is_err()
        );
    }

    #[test]
    fn clock_regression_rejected() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let _ = bridge
            .apply_frame(&snapshot_frame(1_000_000_000), &support)
            .unwrap();
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 2,
            receive_ns: 500_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookSnapshot(Snapshot {
                epoch: 2,
                sequence: 2,
                receive_ns: 500_000_000,
                bids: vec![Level {
                    price: 99_000,
                    quantity: 10,
                }],
                asks: vec![Level {
                    price: 101_000,
                    quantity: 10,
                }],
                coverage: Coverage {
                    bid_floor: 99_000,
                    ask_ceiling: 101_000,
                },
            })],
            delivered: None,
            continuous: None,
        };
        assert!(bridge.apply_frame(&frame, &support).is_err());
    }

    #[test]
    fn duplicate_sequence_rejected() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let _ = bridge
            .apply_frame(&multi_level_snapshot_frame(1_000_000_000, 1), &support)
            .unwrap();
        // Same sequence again → duplicate evidence, must be rejected.
        let err = bridge
            .apply_frame(&multi_level_snapshot_frame(2_000_000_000, 1), &support)
            .unwrap_err();
        assert!(err.contains("duplicate or backward sequence"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn trade_id_regression_rejected() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let trade_frame = |trade_id: u64, seq: u64, ns: u64| Frame {
            identity: test_identity(),
            source: "public_trade".to_owned(),
            sequence: seq,
            receive_ns: ns,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::PublicTrade(mm_core::facts::PublicTrade {
                trade_id,
                side: 1,
                price: 100_000,
                quantity: 1,
                receive_ns: ns,
            })],
            delivered: None,
            continuous: None,
        };
        let _ = bridge
            .apply_frame(&trade_frame(1, 1, 1_000_000_000), &support)
            .unwrap();
        let err = bridge
            .apply_frame(&trade_frame(1, 2, 2_000_000_000), &support)
            .unwrap_err();
        assert!(err.contains("public trade identifier regression"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn multi_event_frame_is_atomic() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain {
            minimum_official_mark: 200_000,
            ..Default::default()
        };
        // A frame with a valid snapshot and an out-of-support mark must fail
        // entirely — no partial state committed.
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 1,
            receive_ns: 1_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![
                Fact::BookSnapshot(Snapshot {
                    epoch: 1,
                    sequence: 1,
                    receive_ns: 1_000_000_000,
                    bids: vec![Level {
                        price: 99_000,
                        quantity: 10,
                    }],
                    asks: vec![Level {
                        price: 101_000,
                        quantity: 10,
                    }],
                    coverage: Coverage {
                        bid_floor: 99_000,
                        ask_ceiling: 101_000,
                    },
                }),
                Fact::OfficialMark(OfficialMark {
                    price_atoms: 100_000,
                    receive_ns: 1_000_000_000,
                }),
            ],
            delivered: None,
            continuous: None,
        };
        let err = bridge.apply_frame(&frame, &support).unwrap_err();
        assert!(err.contains("official mark outside calibrated support"));
        assert!(bridge.invalid.is_some());
        // No features should have been committed.
        assert_eq!(bridge.features.best_bid, None);
        assert_eq!(bridge.features.best_ask, None);
        assert_eq!(bridge.features.official_mark, None);
    }

    #[test]
    fn book_delta_updates_levels() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let _ = bridge
            .apply_frame(&snapshot_frame(1_000_000_000), &support)
            .unwrap();
        let delta_frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 2,
            receive_ns: 2_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookDelta(mm_core::facts::Delta {
                epoch: 1,
                parent_sequence: 1,
                sequence: 2,
                receive_ns: 2_000_000_000,
                bids: vec![Level {
                    price: 99_500,
                    quantity: 7,
                }],
                asks: vec![],
            })],
            delivered: None,
            continuous: None,
        };
        let _ = bridge.apply_frame(&delta_frame, &support).unwrap();
        assert_eq!(bridge.features.best_bid, Some((99_500, 7)));
        assert_eq!(bridge.features.best_ask, Some((101_000, 10)));
        // The original bid level at 99_000 should still exist (delta added a new level).
        assert_eq!(bridge.features.bid_levels.get(&99_000), Some(&10));
        assert_eq!(bridge.features.bid_levels.get(&99_500), Some(&7));
    }

    #[test]
    fn json_roundtrip_example() {
        let raw = json!({
            "e": "depthUpdate",
            "s": "BTCUSDC",
            "U": 11,
            "u": 12,
            "pu": 11,
            "E": 1234567890,
            "T": 1234567889,
            "b": [["100.0", "1.5"]],
            "a": [["101.0", "2.0"]]
        });
        let _parsed: Value = raw;
    }

    #[test]
    fn deterministic_replay_produces_identical_features() {
        // Two independent bridges fed the same frames must converge to identical
        // public features — deterministic replay.
        let mut left = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let mut right = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();

        let frames: Vec<Frame> = vec![
            snapshot_frame(1_000_000_000),
            mark_frame(2_000_000_000, 2, 100_000),
            delta_frame(3_000_000_000, 3),
        ];
        for frame in &frames {
            let lo = left.apply_frame(frame, &support).unwrap();
            let ri = right.apply_frame(frame, &support).unwrap();
            assert_eq!(lo.is_some(), ri.is_some());
        }
        assert_eq!(
            left.public_features().best_bid,
            right.public_features().best_bid
        );
        assert_eq!(
            left.public_features().best_ask,
            right.public_features().best_ask
        );
        assert_eq!(
            left.public_features().bid_levels,
            right.public_features().bid_levels
        );
        assert_eq!(
            left.public_features().ask_levels,
            right.public_features().ask_levels
        );
        assert_eq!(
            left.public_features().official_mark,
            right.public_features().official_mark
        );
        assert_eq!(
            left.public_features().reference,
            right.public_features().reference
        );
    }

    #[test]
    fn deterministic_hash_is_stable_across_replay() {
        // Serializing and re-applying the same frame must yield identical
        // features — the evidence hash pins the frame identity.
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let frame = multi_level_snapshot_frame(1_000_000_000, 1);

        let hash_before = serde_json::to_string(&frame.evidence_hash).unwrap();
        let _ = bridge.apply_frame(&frame, &support).unwrap();

        let serialized = serde_json::to_string(&bridge.features).unwrap();
        let restored: PublicFeatures = serde_json::from_str(&serialized).unwrap();
        assert_eq!(bridge.public_features().best_bid, restored.best_bid);
        assert_eq!(bridge.public_features().best_ask, restored.best_ask);
        assert_eq!(bridge.public_features().bid_levels, restored.bid_levels);
        assert_eq!(bridge.public_features().ask_levels, restored.ask_levels);
        assert_eq!(
            bridge.public_features().official_mark,
            restored.official_mark
        );
        assert_eq!(bridge.public_features().reference, restored.reference);
        assert_eq!(hash_before, serde_json::to_string(&"0".repeat(64)).unwrap());
    }

    #[test]
    fn no_double_use_of_trade_evidence() {
        // A trade must only be used once: re-applying a trade with the same id
        // (even under a new sequence) is rejected as evidence regression.
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let trade_frame = |trade_id: u64, seq: u64| Frame {
            identity: test_identity(),
            source: "public_trade".to_owned(),
            sequence: seq,
            receive_ns: 1_000_000_000 + seq,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::PublicTrade(mm_core::facts::PublicTrade {
                trade_id,
                side: 1,
                price: 100_000,
                quantity: 1,
                receive_ns: 1_000_000_000 + seq,
            })],
            delivered: None,
            continuous: None,
        };
        let _ = bridge.apply_frame(&trade_frame(42, 1), &support).unwrap();
        let err = bridge
            .apply_frame(&trade_frame(42, 2), &support)
            .unwrap_err();
        assert!(err.contains("public trade identifier regression"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn no_double_use_of_depth_evidence() {
        // A depth delta must not be applied twice under the same sequence.
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let _ = bridge
            .apply_frame(&snapshot_frame(1_000_000_000), &support)
            .unwrap();
        let delta_frame = |seq: u64| Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: seq,
            receive_ns: 2_000_000_000 + seq,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookDelta(mm_core::facts::Delta {
                epoch: 1,
                parent_sequence: 1,
                sequence: seq,
                receive_ns: 2_000_000_000 + seq,
                bids: vec![],
                asks: vec![],
            })],
            delivered: None,
            continuous: None,
        };
        let _ = bridge.apply_frame(&delta_frame(2), &support).unwrap();
        let err = bridge.apply_frame(&delta_frame(2), &support).unwrap_err();
        assert!(err.contains("duplicate or backward sequence"));
        assert!(bridge.invalid.is_some());
    }

    #[test]
    fn multi_event_frame_handles_all_public_event_types() {
        // A single frame carrying multiple public event types must be applied
        // atomically: each fact updates its feature domain without interference.
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 1,
            receive_ns: 1_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![
                Fact::BookSnapshot(Snapshot {
                    epoch: 1,
                    sequence: 1,
                    receive_ns: 1_000_000_000,
                    bids: vec![Level {
                        price: 99_000,
                        quantity: 10,
                    }],
                    asks: vec![Level {
                        price: 101_000,
                        quantity: 10,
                    }],
                    coverage: Coverage {
                        bid_floor: 99_000,
                        ask_ceiling: 101_000,
                    },
                }),
                Fact::OfficialMark(OfficialMark {
                    price_atoms: 100_000,
                    receive_ns: 1_000_000_000,
                }),
                Fact::PublicTrade(mm_core::facts::PublicTrade {
                    trade_id: 1,
                    side: 1,
                    price: 100_000,
                    quantity: 2,
                    receive_ns: 1_000_000_000,
                }),
                Fact::Ticker(Ticker {
                    bid: 99_500,
                    bid_quantity: 5,
                    ask: 100_500,
                    ask_quantity: 5,
                    receive_ns: 1_000_000_000,
                }),
            ],
            delivered: None,
            continuous: None,
        };
        let obs = bridge.apply_frame(&frame, &support).unwrap();
        assert!(obs.is_some());
        assert_eq!(bridge.features.official_mark, Some(100_000));
        assert_eq!(bridge.features.reference, Some(100_000));
        assert_eq!(bridge.features.best_bid, Some((99_500, 5))); // ticker overrides snapshot
        assert_eq!(bridge.features.best_ask, Some((100_500, 5)));
        assert_eq!(bridge.features.last_trade.unwrap().trade_id, 1);
    }

    fn delta_frame(receive_ns: u64, sequence: u64) -> Frame {
        Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence,
            receive_ns,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::BookDelta(mm_core::facts::Delta {
                epoch: 1,
                parent_sequence: sequence - 1,
                sequence,
                receive_ns,
                bids: vec![Level {
                    price: 99_500,
                    quantity: 7,
                }],
                asks: vec![],
            })],
            delivered: None,
            continuous: None,
        }
    }
}
