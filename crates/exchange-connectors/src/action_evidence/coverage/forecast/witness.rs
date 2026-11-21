use super::*;

#[derive(Debug, Serialize)]
pub struct ObservedLeg {
    pub trade_id: u64,
    pub booking_wal_sequence: Option<u64>,
    pub source: String,
    pub evidence_sha256: Option<String>,
    pub venue_execution_ms: Option<u64>,
    pub venue_event_ms: Option<u64>,
    pub receipt_server_ms: Option<mm_core::request_budget::TimeRange>,
    pub clock_evidence_sha256: Option<String>,
    /// Bounds in local elapsed nanoseconds. The two waits sum to receive minus attempt.
    pub match_to_notification_ns: [u64; 2],
    pub attempt_to_match_ns: [u64; 2],
    pub price_atoms: i64,
    pub quantity_atoms: i64,
    /// Local monotonic receive time of the original private notification.
    pub receive_ns: u64,
}

#[derive(Debug, Serialize)]
pub struct ObservedPostOutcome {
    pub decision_wal_sequence: u64,
    pub post_command_id: u64,
    pub order_id: u64,
    pub attempt_ns: u64,
    pub horizon_end_ns: u64,
    pub mark_receive_ns: u64,
    pub mark_price_atoms: i64,
    pub notified_quantity_atoms: i64,
    pub notified_notional_product_atoms: i128,
    pub notified_legs: Vec<ObservedLeg>,
    /// Side times (observed mark minus VWAP of attributable, notified legs).
    pub signed_markout_at_observed_mark_ticks: f64,
    pub signed_markout_at_exact_horizon_ticks_for_notified_legs: Option<f64>,
    /// Cohort evidence can come from a different queue belief or time to T.
    pub same_predictive_state: bool,
}

pub(super) fn observed_post_outcome(
    row: &Observation,
    command: u64,
    order: u64,
    side: i8,
    deadline: u64,
    tick: i64,
    current: &FrozenPredictor,
    historical: &FrozenPredictor,
) -> Result<Option<ObservedPostOutcome>> {
    let Some((legs, quantity, notional, markout)) = notified_legs(
        &row.fills,
        command,
        order,
        side,
        row.decision_ns,
        deadline,
        row.mature_mark_atoms,
        tick,
        row.unknown_interval,
    )?
    else {
        return Ok(None);
    };
    Ok(Some(ObservedPostOutcome {
        decision_wal_sequence: row.proposal_wal_sequence,
        post_command_id: command,
        order_id: order,
        attempt_ns: row.decision_ns,
        horizon_end_ns: deadline,
        mark_receive_ns: row.mature_ns,
        mark_price_atoms: row.mature_mark_atoms,
        notified_quantity_atoms: quantity,
        notified_notional_product_atoms: notional,
        notified_legs: legs,
        signed_markout_at_observed_mark_ticks: markout,
        signed_markout_at_exact_horizon_ticks_for_notified_legs: (deadline == row.mature_ns)
            .then_some(markout),
        same_predictive_state: predictive_state_key(current)? == predictive_state_key(historical)?,
    }))
}

fn predictive_state_key(p: &FrozenPredictor) -> Result<String> {
    // Prior to intervention. The selected proposal itself is outside this key.
    controller::fingerprint(&(
        &p.posterior,
        &p.terminal_time,
        &p.resource_state_sha256,
        &p.execution_state_sha256,
        &p.observation_state_sha256,
        &p.source_state_sha256,
        &p.numerical_error,
    ))
}

fn notified_legs(
    fills: &[FillEvidence],
    command: u64,
    order: u64,
    side: i8,
    attempt: u64,
    deadline: u64,
    mark: i64,
    tick: i64,
    unknown_interval: bool,
) -> Result<Option<(Vec<ObservedLeg>, i64, i128, f64)>> {
    if !matches!(side, -1 | 1) || tick <= 0 || mark <= 0 || deadline < attempt {
        return Err("invalid Post outcome units or clock".into());
    }
    let mut legs = Vec::new();
    let mut quantity = 0i64;
    let mut notional = 0i128;
    for fill in fills {
        let Some(receive_ns) = fill.receive_ns else {
            continue;
        };
        if !(attempt..=deadline).contains(&receive_ns)
            || fill.source.as_deref().and_then(private_fill_source)
                != Some(PrivateFillSource::Notification)
            || !fill.booking.as_ref().map_or(!unknown_interval, |b| {
                b.original_exposure_known && b.post_command_id == command && b.order_id == order
            })
        {
            continue;
        }
        let trade = &fill.trade;
        if trade.side != i64::from(side) || trade.price <= 0 || trade.quantity <= 0 {
            return Err("invalid attributable private execution".into());
        }
        quantity = quantity
            .checked_add(trade.quantity)
            .ok_or("notified quantity overflow")?;
        notional = notional
            .checked_add(i128::from(trade.price) * i128::from(trade.quantity))
            .ok_or("notified notional overflow")?;
        legs.push(ObservedLeg {
            trade_id: trade.id,
            source: fill.source.clone().ok_or("missing private source")?,
            evidence_sha256: fill.evidence_hash.clone(),
            venue_execution_ms: None,
            venue_event_ms: None,
            receipt_server_ms: None,
            clock_evidence_sha256: None,
            match_to_notification_ns: [0, receive_ns - attempt],
            attempt_to_match_ns: [0, receive_ns - attempt],
            booking_wal_sequence: fill.booking.as_ref().map(|b| b.wal_sequence),
            price_atoms: trade.price,
            quantity_atoms: trade.quantity,
            receive_ns,
        });
    }
    if quantity == 0 {
        return Ok(None);
    }
    legs.sort_by_key(|leg| (leg.receive_ns, leg.trade_id));
    let change = i128::from(mark) * i128::from(quantity) - notional;
    let markout =
        f64::from(side) * change as f64 / (i128::from(quantity) * i128::from(tick)) as f64;
    Ok(Some((legs, quantity, notional, markout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(id: u64, receive_ns: u64, price: i64, quantity: i64) -> FillEvidence {
        FillEvidence {
            trade: mm_core::ledger::Trade {
                symbol: "BTCUSDC".into(),
                id,
                side: -1,
                quantity,
                price,
                fee: None,
                fee_residual: 0,
            },
            booking: Some(FillBooking {
                post_command_id: 19,
                order_id: 19,
                wal_sequence: id + 20,
                original_exposure_known: true,
            }),
            source: Some("private/ORDER_TRADE_UPDATE".into()),
            evidence_hash: None,
            receive_ns: Some(receive_ns),
        }
    }
    #[test]
    fn signed_partial_markout_uses_window_and_original_exposure() -> Result<()> {
        let mut fills = vec![
            leg(1, 9, 100, 2),
            leg(2, 8, 106, 1),
            leg(3, 11, 500, 10),
            leg(4, 5, 500, 9),
            leg(5, 7, 500, 9),
        ];
        fills[3].booking.as_mut().unwrap().original_exposure_known = false;
        fills[4].source = Some("private/history".into());
        let (legs, qty, notional, signed) =
            notified_legs(&fills, 19, 19, -1, 1, 10, 98, 2, true)?.unwrap();
        assert_eq!(
            legs.iter().map(|leg| leg.trade_id).collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!((qty, notional, signed), (3, 306, 2.));
        assert!(notified_legs(&fills, 19, 19, -1, 1, 6, 98, 2, true)?.is_none());
        Ok(())
    }
}

impl ForecastCoverage {
    /// Join only bytes already committed by this Fill at this Core cut. A
    /// stream timestamp without the matching raw hash cannot identify a leg.
    pub fn attach_execution_clocks(
        &mut self,
        path: &Path,
        max_record: usize,
        symbol: &str,
        account: &str,
    ) -> Result<()> {
        let mut wanted = BTreeMap::new();
        for (i, row) in self.observed_post_outcomes.iter().enumerate() {
            for (j, leg) in row.notified_legs.iter().enumerate() {
                if let Some(hash) = &leg.evidence_sha256 {
                    wanted
                        .entry((hash.clone(), leg.receive_ns))
                        .or_insert_with(Vec::new)
                        .push((i, j));
                }
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        for record in Journal::reader(path, max_record)? {
            let record = record?;
            let Some(input) = record.payload.get("Input") else {
                continue;
            };
            if input["kind"] != "private" {
                continue;
            }
            let input: crate::stream::Record =
                serde_json::from_value(input.clone()).map_err(|e| e.to_string())?;
            if input.environment != crate::Environment::Live
                || input.venue != crate::Venue::Binance
                || input.symbol != symbol
            {
                continue;
            }
            let Some(raw) = input.raw else { continue };
            let Some(positions) = wanted.remove(&(crate::hash(raw.as_bytes()), input.receive_ns))
            else {
                continue;
            };
            let payload: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            for (i, j) in positions {
                let sample = &mut self.observed_post_outcomes[i];
                let leg = &mut sample.notified_legs[j];
                let (execution, event) =
                    venue_clocks(&payload, account, symbol, &leg.source, leg.trade_id)?;
                if let Some(range) = leg.receipt_server_ms {
                    let elapsed = leg.receive_ns - sample.attempt_ns;
                    let [lower, upper] = notification_delay_ns(range, execution, elapsed)?;
                    leg.match_to_notification_ns = [lower, upper];
                    leg.attempt_to_match_ns = [elapsed - upper, elapsed - lower];
                }
                leg.venue_execution_ms = Some(execution);
                leg.venue_event_ms = event;
            }
            if wanted.is_empty() {
                break;
            }
        }
        Ok(())
    }
}

// Exchange timestamps locate milliseconds, not points in nanoseconds. Use
// the pre-existing Core clock proof's outer hull including quantization.
fn notification_delay_ns(
    range: mm_core::request_budget::TimeRange,
    execution_ms: u64,
    elapsed: u64,
) -> Result<[u64; 2]> {
    let unit = 1_000_000i128;
    let execution = i128::from(execution_ms) * unit;
    let lo = (i128::from(range.lower_ms) * unit - (execution + unit - 1)).max(0);
    let hi = ((i128::from(range.upper_ms) + 1) * unit - 1 - execution).min(i128::from(elapsed));
    if hi < lo {
        return Err("private execution, receipt clock proof and attempt order disagree".into());
    }
    Ok([lo as u64, hi as u64])
}

#[cfg(test)]
#[test]
fn delayed_notification_intersects_quantized_server_clock_and_causality() {
    use mm_core::request_budget::TimeRange;
    let range = TimeRange {
        lower_ms: 1000,
        upper_ms: 1002,
    };
    assert_eq!(
        notification_delay_ns(range, 995, 6_000_000).unwrap(),
        [4_000_001, 6_000_000]
    );
    assert!(notification_delay_ns(range, 1003, 10_000_000).is_err());
    assert!(notification_delay_ns(range, 995, 4_000_000).is_err());
}

fn venue_clocks(
    payload: &serde_json::Value,
    account: &str,
    symbol: &str,
    source: &str,
    trade_id: u64,
) -> Result<(u64, Option<u64>)> {
    let v = payload.get("data").unwrap_or(payload);
    let fill = match (source, v["e"].as_str()) {
        ("private/ORDER_TRADE_UPDATE", Some("ORDER_TRADE_UPDATE")) if v["o"]["x"] == "TRADE" => {
            &v["o"]
        }
        ("private/TRADE_LITE", Some("TRADE_LITE")) => v,
        _ => return Err("raw record differs from committed Fill source".into()),
    };
    let native = crate::private::text(&fill["t"])?;
    let core_id = crate::private::scoped_trade_identity(
        crate::Venue::Binance,
        crate::Environment::Live,
        account,
        symbol,
        &native,
    )?
    .0;
    if core_id != trade_id || fill["s"].as_str() != Some(symbol) {
        return Err("raw execution differs from committed trade identity".into());
    }
    Ok((
        fill["T"]
            .as_u64()
            .ok_or("missing private execution clock")?,
        v["E"].as_u64(),
    ))
}

#[cfg(test)]
#[test]
fn full_and_lite_packets_bind_execution_to_the_committed_trade() {
    let id = crate::private::scoped_trade_identity(
        crate::Venue::Binance,
        crate::Environment::Live,
        "account-a",
        "BTCUSDC",
        "17",
    )
    .unwrap()
    .0;
    let full = serde_json::json!({"e":"ORDER_TRADE_UPDATE","T":502,"E":503,"o":{"s":"BTCUSDC","x":"TRADE","t":17,"T":499}});
    let lite = serde_json::json!({"data":{"e":"TRADE_LITE","s":"BTCUSDC","t":17,"T":499}});
    assert_eq!(
        venue_clocks(
            &full,
            "account-a",
            "BTCUSDC",
            "private/ORDER_TRADE_UPDATE",
            id
        )
        .unwrap(),
        (499, Some(503))
    );
    assert_eq!(
        venue_clocks(&lite, "account-a", "BTCUSDC", "private/TRADE_LITE", id).unwrap(),
        (499, None)
    );
    assert!(
        venue_clocks(
            &full,
            "other-account",
            "BTCUSDC",
            "private/ORDER_TRADE_UPDATE",
            id
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn persisted_packets_only_refine_committed_legs() -> Result<()> {
    use mm_core::request_budget::TimeRange;
    let symbol = "BTCUSDC";
    let account = "test-account";
    let time = 10_000_000;
    let raw = r#"{"e":"TRADE_LITE","s":"BTCUSDC","t":17,"T":995,"E":996}"#;
    let id = crate::private::scoped_trade_identity(
        crate::Venue::Binance,
        crate::Environment::Live,
        account,
        symbol,
        "17",
    )?
    .0;
    let cut = CoreWatermark {
        sequence: 1,
        chain_hash: "0".repeat(64),
    };
    let leg = |hash: String, receive_ns| ObservedLeg {
        trade_id: id,
        booking_wal_sequence: Some(1),
        source: "private/TRADE_LITE".into(),
        evidence_sha256: Some(hash),
        venue_execution_ms: None,
        venue_event_ms: None,
        receipt_server_ms: Some(TimeRange {
            lower_ms: 1000,
            upper_ms: 1001,
        }),
        clock_evidence_sha256: Some("a".repeat(64)),
        match_to_notification_ns: [0, receive_ns],
        attempt_to_match_ns: [0, receive_ns],
        price_atoms: 100,
        quantity_atoms: 1,
        receive_ns,
    };
    let mut coverage = ForecastCoverage {
        format: "p2-order-forecast-coverage-v2",
        forecast_cut: cut.clone(),
        evidence_cut: cut,
        forecast_core_sequence: 1,
        forecast_clock_ns: time,
        horizon_ns: time,
        action_id: "post".into(),
        contract_sha256: String::new(),
        source_artifact_sha256: String::new(),
        source_mode: 0,
        template_sha256: None,
        cohort_sha256: None,
        mature_fill_support: FillSupport::Unidentified,
        cohort_fill_support: FillSupport::Unidentified,
        own_sample_decision_wal_sequences: vec![],
        family_groups: vec![],
        observed_post_outcomes: vec![ObservedPostOutcome {
            decision_wal_sequence: 1,
            post_command_id: 1,
            order_id: 1,
            attempt_ns: 0,
            horizon_end_ns: time + 1,
            mark_receive_ns: time + 1,
            mark_price_atoms: 100,
            notified_quantity_atoms: 3,
            notified_notional_product_atoms: 300,
            notified_legs: vec![
                leg(crate::hash(raw.as_bytes()), time),
                leg(crate::hash(raw.as_bytes()), time + 1),
                leg(crate::hash(b"other"), time),
            ],
            signed_markout_at_observed_mark_ticks: 0.,
            signed_markout_at_exact_horizon_ticks_for_notified_legs: Some(0.),
            same_predictive_state: false,
        }],
    };
    let dir = std::env::temp_dir().join(format!(
        "p2-clock-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("raw.wal");
    let mut journal = Journal::create(&path, 65536)?;
    journal.append(&serde_json::json!({"Input": {"venue":"binance", "environment":"live", "symbol":symbol, "connection":1, "receive_ns":time, "kind":"private", "payload":{}, "raw":raw}}))?;
    drop(journal);
    let wrong_account = coverage.attach_execution_clocks(&path, 65536, symbol, "different-account");
    let correct_account = coverage.attach_execution_clocks(&path, 65536, symbol, account);
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    assert!(wrong_account.is_err());
    correct_account?;
    let legs = &coverage.observed_post_outcomes[0].notified_legs;
    assert_eq!(
        (legs[0].venue_execution_ms, legs[0].venue_event_ms),
        (Some(995), Some(996))
    );
    assert_eq!(legs[0].match_to_notification_ns, [4_000_001, 6_999_999]);
    assert_eq!(legs[0].attempt_to_match_ns, [3_000_001, 5_999_999]);
    for missing in &legs[1..] {
        assert!(missing.venue_execution_ms.is_none());
        assert_eq!(missing.match_to_notification_ns, [0, missing.receive_ns]);
    }
    Ok(())
}
