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
use std::collections::BTreeMap;

/// Derived public observation features for one venue connection.
#[derive(Debug, Clone)]
pub struct PublicFeatures {
    pub reference: Option<i64>,
    pub best_bid: Option<(i64, i64)>,
    pub best_ask: Option<(i64, i64)>,
    pub last_trade: Option<PublicTrade>,
    pub last_ticker: Option<Ticker>,
}

/// Per-source observation cursor. Tracks the last applied sequence/time so
/// delayed or duplicate delivery never regresses state.
#[derive(Debug, Clone, Default)]
pub struct SourceCursor {
    pub last_sequence: u64,
    pub last_receive_ns: u64,
}

/// Observation bridge per venue/symbol. Applies canonical frames to derive the
/// public observation delivered to the joint QVI controller.
pub struct ObservationBridge {
    pub venue: Venue,
    pub identity: Identity,
    pub cursor: BTreeMap<String, SourceCursor>,
    pub features: PublicFeatures,
    pub coverage: Option<Coverage>,
    pub invalid: Option<String>,
}
impl ObservationBridge {
    pub fn new(venue: Venue, identity: Identity) -> Result<Self> {
        identity.validate()?;
        Ok(Self {
            venue,
            identity,
            cursor: BTreeMap::new(),
            features: PublicFeatures {
                reference: None,
                best_bid: None,
                best_ask: None,
                last_trade: None,
                last_ticker: None,
            },
            coverage: None,
            invalid: None,
        })
    }

    /// Apply one canonical frame. Returns a `ContinuousObservation` when the
    /// frame carries observation-ready public facts; returns `Ok(None)` for
    /// non-observation frames (e.g. order receipts that do not move public state).
    /// A support violation (market outside calibrated domain) sets `invalid` and
    /// fails closed — no observation is emitted.
    pub fn apply_frame(
        &mut self,
        frame: &Frame,
        support: &SupportDomain,
    ) -> Result<Option<ContinuousObservation>> {
        if self.invalid.is_some() {
            return Err("bridge support invalid; no new observation allowed".into());
        }
        let mut emitted = None;
        for fact in &frame.facts {
            match fact {
                Fact::OfficialMark(mark) => {
                    self.validate_clock(mark.receive_ns, &frame.source, frame.receive_ns)?;
                    self.features.reference = Some(mark.price_atoms);
                    if let Err(reason) = support.reference_ok(mark.price_atoms) {
                        self.invalid = Some(reason.clone());
                        return Err(reason);
                    }
                    emitted = Some(ContinuousObservation {
                        flow_id: "public_batch".to_owned(),
                        label: Some("mark".to_owned()),
                        options: Propagation {
                            maximum_step: support.max_step_seconds,
                            maximum_steps: support.max_steps,
                            tolerance: support.tolerance,
                        },
                    });
                }
                Fact::BookSnapshot(snapshot) => {
                    self.validate_clock(snapshot.receive_ns, &frame.source, frame.receive_ns)?;
                    self.coverage = Some(snapshot.coverage.clone());
                    self.features.best_bid = snapshot
                        .bids
                        .iter()
                        .map(|l| (l.price, l.quantity))
                        .min_by_key(|(p, _)| *p);
                    self.features.best_ask = snapshot
                        .asks
                        .iter()
                        .map(|l| (l.price, l.quantity))
                        .min_by_key(|(p, _)| *p);
                }
                Fact::BookDelta(delta) => {
                    self.validate_clock(delta.receive_ns, &frame.source, frame.receive_ns)?;
                    self.coverage = Some(Coverage {
                        bid_floor: delta.bids.iter().map(|l| l.price).min().unwrap_or(0),
                        ask_ceiling: delta.asks.iter().map(|l| l.price).max().unwrap_or(0),
                    });
                }
                Fact::PublicTrade(trade) => {
                    self.validate_clock(trade.receive_ns, &frame.source, frame.receive_ns)?;
                    self.features.last_trade = Some(trade.clone());
                }
                Fact::Ticker(ticker) => {
                    self.validate_clock(ticker.receive_ns, &frame.source, frame.receive_ns)?;
                    self.features.last_ticker = Some(ticker.clone());
                    self.features.best_bid = Some((ticker.bid, ticker.bid_quantity));
                    self.features.best_ask = Some((ticker.ask, ticker.ask_quantity));
                }
                Fact::BookInvalid(reason) => {
                    self.invalid = Some(format!("book invalidation: {reason}"));
                    return Err(self.invalid.as_ref().unwrap().clone());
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
        }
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

    fn validate_clock(&mut self, event_ns: u64, source: &str, receive_ns: u64) -> Result<()> {
        let cursor = self.cursor.entry(source.to_owned()).or_default();
        if event_ns < cursor.last_receive_ns && event_ns != 0 {
            return Err(format!("{source} event clock regression"));
        }
        if receive_ns < cursor.last_receive_ns {
            return Err(format!("{source} receive clock regression"));
        }
        cursor.last_sequence = cursor.last_sequence.saturating_add(1);
        cursor.last_receive_ns = receive_ns;
        Ok(())
    }
}

/// Calibrated support domain for observation acceptance. A market observation
/// outside this domain fails closed — no interpolated values, no zeroed risk.
pub struct SupportDomain {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
    pub minimum_reference: i64,
    pub maximum_reference: i64,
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
    fn mark_emits_observation() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain::default();
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 2,
            receive_ns: 2_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::OfficialMark(OfficialMark {
                price_atoms: 100_000,
                receive_ns: 2_000_000_000,
            })],
            delivered: None,
            continuous: None,
        };
        let obs = bridge.apply_frame(&frame, &support).unwrap();
        assert!(obs.is_some());
        assert_eq!(bridge.features.reference, Some(100_000));
    }

    #[test]
    fn mark_outside_support_fails_closed() {
        let mut bridge = ObservationBridge::new(Venue::Binance, test_identity()).unwrap();
        let support = SupportDomain {
            minimum_reference: 200_000,
            ..Default::default()
        };
        let frame = Frame {
            identity: test_identity(),
            source: "public_book".to_owned(),
            sequence: 2,
            receive_ns: 2_000_000_000,
            evidence_hash: "0".repeat(64),
            facts: vec![Fact::OfficialMark(OfficialMark {
                price_atoms: 100_000,
                receive_ns: 2_000_000_000,
            })],
            delivered: None,
            continuous: None,
        };
        let err = bridge.apply_frame(&frame, &support).unwrap_err();
        assert!(err.contains("outside reference support"));
        assert!(bridge.invalid.is_some());
        // After failing closed, no more observations.
        let err2 = bridge
            .apply_frame(&snapshot_frame(3_000_000_000), &support)
            .unwrap_err();
        assert!(err2.contains("bridge support invalid"));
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
}
