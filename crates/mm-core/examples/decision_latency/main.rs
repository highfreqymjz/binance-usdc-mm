//! Offline latency harness for one live decision (`State::decide`).
//!
//! Not part of any production binary. It assembles a synthetic but
//! production-shaped SOLUSDC cut and times `State::decide` on it:
//! - contract units of SOLUSDC (tick 0.01, lot 0.01 SOL), 50 USDC at 5×
//!   isolated (funded domain ±345 lots), Binance USD-M request limits;
//! - the public market law fitted by the production fitter
//!   (`fit_hawkes`, two aggressor channels, the deployment trade-size
//!   edges) on a subcritical synthetic tape of one hour;
//! - a book 20 levels deep a side (about 15 SOL at the touch), Official
//!   Mark, Funding forecast and history, official clock proof;
//! - the control snapshot published by the production path:
//!   `local_continuation_from_facts` with the Learner's structural exit and
//!   order evidence (`learner.rs`, its sources included verbatim), then
//!   `solve_inventory_reference`.
//! The numbers are local-machine numbers, not the Tokyo host's.
//!
//!     cargo build --release -p mm-core --example decision_latency
//!     decision_latency [decisions=200] [inventory_lots=0] [resting|inflight] [thin] [t7d|t1d|t1h] [f30] [paired] [renewals=2] [deep] [thickbook] [deepqueue]
//!
//! `deep` (with `resting`): the ask rests 15 levels behind its touch, past
//! the queue law's table, to check the background cover end to end: the
//! decision registers the positions, the Learner's solve on the law in
//! force covers them, the next decision reads them, and a reference solved
//! from that one publishes a law covering them from the start (#689 B1);
//! `resting`: a confirmed bid of 60 lots at the touch and an ask of 60 lots
//! one tick behind its touch; `inflight`: the same with a Cancel of the ask
//! sent 29 ms before the cut and unanswered; `thin`: the disposal depth law
//! learns from thin books (5–400 lots a side); `t1d`/`t1h`: the cut lies 1
//! day or 1 hour before the 7-day mandate end T (default 7 days); `f30`:
//! the cut lies 30 minutes before a Funding settlement (default 188.5
//! minutes). Funding settles every 8 hours on the UTC grid with the venue
//! forecast as the cold-start prior; `paired`: instead, every settlement
//! up to T has a local prediction of ±0.01 % around the forecast from 30
//! paired samples (an assumption: no live source yet); `renewals=N`: N
//! more solves after the cold start, each from the reference the last one
//! published, as the Learner renews it (default 2: the standard scenario is
//! a cold start and two renewals; the decisions read the last). The clock proof
//! lasts the Trader's 300 s check
//! interval plus admission and timeout. Peak RSS is reported after the
//! continuation, the reference solve and the first decision.
//!
//! `thickbook`: after the publication the two best levels of each side
//! thicken (3000 and 2100 lots) past the queue positions the published
//! continuation holds; `deepqueue` (with `resting`): the bid's queue belief
//! reaches 3000 lots ahead, past them too. Both check the decision's
//! behaviour past the held table and fail the run when it differs: the
//! first decision solves nothing and says what it left out, the Learner's
//! stage solves what it named, and the next decision reads it.
//!
//! Run it only under a wall-clock alarm and an RSS watchdog: the reference
//! solve runs production code whose failure modes include unbounded loops.
use mm_core::Result;
use serde_json::json;

/// The production structural exit and order evidence builders of the
/// Learner, included verbatim: they read only public Core state.
mod resource_pressure {
    /// The bench's solver memory guard: refuse a single reservation above
    /// 2 GiB (the process also runs under an external RSS watchdog).
    pub fn check_solver_memory(bytes: usize) -> mm_core::Result<()> {
        if bytes > 2 << 30 {
            return Err(format!("bench solver reservation of {bytes} bytes refused"));
        }
        Ok(())
    }
}

mod learner;

fn main() {
    if let Err(error) = run() {
        eprintln!("decision_latency: {error}");
        std::process::exit(1);
    }
}

/// Binance USD-M futures limits: REQUEST_WEIGHT 2400/min, ORDERS 300/10 s and 1200/min.
fn venue_limits() -> std::collections::BTreeMap<String, mm_core::request_budget::Limit> {
    use mm_core::request_budget::Limit;
    [
        ("x-mbx-used-weight-1m".to_owned(), Limit { window_ms: 60_000, capacity: 2_400 }),
        ("x-mbx-order-count-10s".to_owned(), Limit { window_ms: 10_000, capacity: 300 }),
        ("x-mbx-order-count-1m".to_owned(), Limit { window_ms: 60_000, capacity: 1_200 }),
    ].into()
}

/// LOT_SIZE maxQty of the venue's SOLUSDC filter, quantity atoms (0.01 SOL):
/// 1,000,000 SOL. The deployment derives the model support from it
/// (`deploy/bin/mm-mkconfig.py`: maximum_order_lots = maximum_inventory_lots
/// = max_quantity / lot), so anything sized by the support is sized by this.
const VENUE_MAX_QUANTITY_ATOMS: i64 = 100_000_000;

fn config(expires_ns: u64) -> Result<mm_core::engine::Config> {
    let requests = mm_core::request_budget::ManagedRequests {
        budget: mm_core::request_budget::RequestBudget::new(
            1,
            venue_limits(),
            1, 1,
        )?,
        command_costs: ["place", "amend", "cancel", "reduce"].into_iter()
            .map(|kind| (kind.to_owned(), [("x-mbx-order-count-10s".to_owned(), 1_u64), ("x-mbx-order-count-1m".to_owned(), 1)].into()))
            .collect(),
    };
    de(json!({
        "contract": {
            "identity": {
                "venue": "binance", "account": "bench", "instrument": "SOLUSDC",
                "settlement_currency": "USDC", "rules_version": 1, "model_version": 1,
                "mandate_version": 1
            },
            "limits": {
                "symbol": "SOLUSDC", "version": 1,
                "units": { "price_decimals": 2, "quantity_decimals": 2, "tick": 1, "lot": 1 },
                "min_price": 1, "max_price": 10_000_000, "min_quantity": 1, "max_quantity": VENUE_MAX_QUANTITY_ATOMS,
                "min_notional_product_atoms": 50_000
            },
            "market_limits": {
                "symbol": "SOLUSDC", "version": 1,
                "units": { "price_decimals": 2, "quantity_decimals": 2, "tick": 1, "lot": 1 },
                "min_price": 1, "max_price": 10_000_000, "min_quantity": 1, "max_quantity": VENUE_MAX_QUANTITY_ATOMS,
                "min_notional_product_atoms": 50_000
            },
            "multiplier_numerator": 1, "multiplier_denominator": 1, "money_decimals": 4,
            "capabilities": {
                "post_only": true, "cancel": true, "amend_loses_priority": true,
                "reduce_only_limit": true, "reduce_only_market": true
            },
            "account_policy": {
                "leverage": 5, "margin_mode": "isolated", "position_mode": "one_way",
                "auto_add_margin": false
            },
            "maintenance": [{ "floor": 0, "cap": 1_000_000_000_000_000i64, "rate_numerator": 5, "rate_denominator": 1000, "cumulative": 0 }], "exit_reserve_numerator": 0, "exit_reserve_denominator": 1,
            "fee_schedule": {
                "venue": "binance", "instrument": "SOLUSDC", "account": "bench", "source": "offline bench",
                "version": 1, "effective_ms": 1, "expires_ms": null,
                "maker_fee_millibp": 0, "taker_fee_millibp": 4000, "fee_currency": "USDC",
                "eligible": true, "rounding_scale": 8
            }
        },
        "mandate": {
            "loss_reference_equity_product_atoms": 50_0000,
            "capital_authorization": serde_json::to_value(mm_core::risk::CapitalAuthorization::AccountEquity).map_err(|e| e.to_string())?,
            "protected_product_atoms": 0, "maximum_loss_product_atoms": 5_0000,
            "provenance": "offline latency bench",
            "expires_ns": expires_ns, "disposal_cutoff_ns": expires_ns, "quote_sides": { "bid": true, "ask": true }, "exit_policy": "authorized reduce-only disposal",
            "operating": {
                "minimum_profit_rate": 0.0,
                "running_risk_rate_limit": 0.01,
                "request_rate_limit": 1.0,
                "capital_limit": 50.0,
                "operating_stress": { "price_move_bps": 500, "maximum_incremental_loss_product_atoms": 5_0000 },
                "risk_multiplier_step": 0.1, "request_multiplier_step": 0.1, "capital_multiplier_step": 0.1,
                "risk_multiplier_cap": 10.0, "request_multiplier_cap": 10.0, "capital_multiplier_cap": 10.0,
                "maximum_multiplier_step": 1.0, "signal_noise_floor": 1e-9,
                "initial_risk_multiplier": 1.0,
                "evidence_window_seconds": 3600.0,
                // The authorization's review horizon is the 7-day mandate:
                // the finite horizon ends where the clock proof, the Funding
                // calendar or T end it, not at a short review.
                "review_seconds": 7.0 * 86_400.0
            }
        },
        "maximum_orders": 4, "maximum_book_levels": 1000, "maximum_frame_facts": 1000,
        "maximum_sources": 16, "maximum_commands": 4, "requests": requests,
        "safety_policy": {
            "provenance": "offline latency bench", "health_ttl_ms": 30_000, "countdown_ms": 10_000,
            "delivery_budget_ms": 1_000
        }
    }))
}

/// The harness assembles the state from facts directly instead of replaying
/// a WAL, so it marks the installed model and control as WAL-verified the
/// way a checkpoint restore records it (a serde round trip of the state).
fn verified(state: &mm_core::engine::State, control: Option<mm_core::control::snapshot::ControlSnapshot>)
    -> Result<mm_core::engine::State>
{
    // The round trip carries no control snapshot: its value tables can be
    // hundreds of MiB as a JSON value tree, which would dominate the
    // process's memory. The snapshot is installed after it.
    let mut bare = state.clone();
    bare.control = None;
    let mut value = serde_json::to_value(&bare).map_err(|error| error.to_string())?;
    drop(bare);
    let object = value.as_object_mut().ok_or("state is not an object")?;
    object.insert("model_cuts_verified".into(), json!(true));
    // Identities already allocated: the resting orders' and their commands'.
    object.insert("identity_watermarks".into(), json!({ "command": 10, "order": 10 }));
    if control.is_some() {
        object.insert("control_cuts_verified".into(), json!(true));
    }
    let mut verified: mm_core::engine::State = de(value)?;
    verified.control = control.map(std::sync::Arc::new);
    Ok(verified)
}

/// The conditional price response the public learner publishes, as sample
/// means over `tape` by the law's quantity classes: an aggressor trade
/// moves the mid half a tick its way when it changes the touch, and not at
/// all otherwise (the mid is the touch's).
fn price_response(model: &mm_core::control::model::Model, tape: &[(f64, usize, i64)], horizon: f64)
    -> Result<mm_core::joint::response::PriceResponse>
{
    use mm_core::joint::response::{ClassKey, EventImpact, QuantityImpact};
    let channels = &model.market.parameters.channels;
    let mut impacts = Vec::new();
    let mut classes = Vec::new();
    for (index, channel) in channels.iter().enumerate() {
        let sign = if index == 0 { 1.0 } else { -1.0 };
        let categories = ClassKey::categories(&channel.marks);
        let mut sums: Vec<(u64, f64, f64, f64, f64)> = vec![(0, 0.0, 0.0, 0.0, 0.0); categories.len()];
        for &(_, c, lots) in tape.iter().filter(|event| event.1 == index) {
            let _ = c;
            let g = channel.excitation_strength(lots)?;
            // Book-consistent mark: the mid moves only with the touch, half a
            // tick in the aggressor's direction, with the touch-change share
            // of this size (the same share `touch_changed` publishes).
            let changes = (lots as f64 / 1_500.0 + 0.05).min(0.9);
            let class = categories.iter().rposition(|(lower, _)| *lower <= lots).unwrap_or(0);
            let entry = &mut sums[class];
            entry.0 += 1;
            entry.1 += g;
            entry.2 += sign * 0.5 * changes;
            entry.3 += 0.25 * changes;
            entry.4 += lots as f64;
        }
        let mut channel_classes = Vec::new();
        let (mut events, mut g, mut jump, mut jump2) = (0u64, 0.0, 0.0, 0.0);
        for ((lower, _), (n, sg, sj, sj2, sl)) in categories.iter().zip(&sums) {
            if *n == 0 {
                continue;
            }
            let count = *n as f64;
            // The touch changes with a trade that takes about the touch's
            // 1500 lots, plus a floor of other quote changes in its node.
            let touch_changed = ((sl / count / 1_500.0 + 0.05).min(0.9) * count).round() as u64;
            // Every trade of the tape weighs one: weights are counts.
            channel_classes.push(QuantityImpact {
                lower_lots: *lower, weight: count,
                // No covariate tilt on the synthetic tape: the class law is its frequencies.
                tilt: vec![0.0; model.market.features.len()], mean_lots: sl / count, excitation_strength: sg / count,
                jump_weight: count, effective_jump_events: count, jump_ticks: sj / count, jump_ticks_squared: sj2 / count,
                touch_weight: count, touch_changed_weight: touch_changed as f64,
                forecast_weight: count, forecast_error_ticks: 0.0, forecast_error_ticks_squared: 0.04,
            });
            events += n;
            g += sg;
            jump += sj;
            jump2 += sj2;
        }
        // Merge an empty leading class into the first observed one.
        if let Some(first) = channel_classes.first_mut() {
            first.lower_lots = 1;
        }
        let count = events as f64;
        impacts.push(EventImpact {
            weight: count, excitation_strength: g / count, jump_weight: count, effective_jump_events: count,
            jump_ticks: jump / count, jump_ticks_squared: jump2 / count, shared_node_weight: 0.0,
            // No prospective score of a conditional class law: the frequencies apply.
            class_forecast_weight: 0.0, class_log_likelihood: 0.0, class_frequency_log_likelihood: 0.0,
        });
        classes.push(channel_classes);
    }
    mm_core::joint::response::PriceResponse::new(model.market.parameters_sha256.clone(), impacts, classes, Vec::new(), horizon)
}

/// The control snapshot the Learner would publish at this cut: Official
/// Mark risk, the production structural exit and order evidence, the
/// Funding horizon, `local_continuation_from_facts`, then the reference
/// solve `solve_inventory_reference`.
fn control_snapshot(state: &mm_core::engine::State, now_ns: u64, tape: &[(f64, usize, i64)], thin: bool, paired: bool,
    source: Option<&mm_core::control::snapshot::LocalContinuation>)
    -> Result<mm_core::control::snapshot::ControlSnapshot>
{
    use mm_core::control::{interval::Interval, mark_risk::*, snapshot::*};
    let model = state.model.as_deref().ok_or("no model")?;
    let authorization = state.config.mandate.operating.as_ref().ok_or("no operating authorization")?;
    let through = watermark(1);
    let started = std::time::Instant::now();
    // The cold-start Funding prior (#646): the venue's own forecast is the
    // point of the next settlement, its support the adjusted rate bounds.
    // `paired`: a local prediction for every settlement up to T instead.
    let forecast = state.funding_forecast.as_ref().ok_or("no Funding forecast")?;
    let history = state.funding_history.as_ref().ok_or("no Funding history")?;
    let following_ms = history.following_regular_settlement_ms(forecast.next_funding_ms)
        .ok_or("no following regular settlement")?;
    let cadence_ms = following_ms - forecast.next_funding_ms;
    let (floor, cap) = history.adjusted_rate_bounds.ok_or("no adjusted rate bounds")?;
    let scale = 1e18;
    let point_rate = forecast.rate_interval()?.midpoint();
    let end_ms = state.config.mandate.expires_ns.unwrap_or(now_ns) / 1_000_000;
    let mut predictions = Vec::new();
    let mut target_ms = forecast.next_funding_ms;
    while target_ms <= end_ms + cadence_ms && (paired || predictions.is_empty()) {
        let rate = if predictions.is_empty() && !paired {
            Interval { lower: floor as f64 / scale, upper: cap as f64 / scale }.hull(Interval::point(point_rate))
        } else {
            Interval { lower: point_rate - 1e-4, upper: point_rate + 1e-4 }
        };
        predictions.push(mm_core::facts::LocalFundingPrediction {
            cash: mm_core::facts::SettlementCash {
                per_long_lot: -point_rate * state.official_mark_point_money_per_lot()?.ok_or("missing benchmark mark")?,
                conditional_per_long_lot: Default::default(),
            },
            target_ms, rate, point_rate, point_data_weight: if paired { 30.0 } else { 0.0 },
            evidence_sha256: mm_core::joint::controller::fingerprint(&("bench-funding-prediction", forecast, history, target_ms, paired))?,
        });
        target_ms += cadence_ms;
    }
    let funding = state.funding_horizon_from_facts(model, &through, &predictions)?;
    eprintln!("operating horizon: {:.1} s to the finite-horizon end ({} Funding settlements inside), T in {:.1} h",
        funding.operating_end_ns.saturating_sub(now_ns) as f64 / 1e9, funding.settlements.len(),
        state.config.mandate.expires_ns.unwrap_or(0).saturating_sub(now_ns) as f64 / 3.6e12);
    let end = funding.operating_end_ns;
    let response = price_response(model, tape, end.saturating_sub(now_ns) as f64 / 1e9)?;
    let rate = Interval { lower: 0.8, upper: 1.2 };
    let mark = OfficialMarkRiskEvidence {
        through: through.clone(),
        conditional_law_sha256: mm_core::joint::controller::fingerprint(&("bench-mark-law", &response))?,
        future_domain_evidence_sha256: mm_core::joint::controller::fingerprint(&(
            "local-official-mark-renewal-estimate-v1", state.working_transition_cut()?, end,
        ))?,
        market_parameters_sha256: model.market.parameters_sha256.clone(),
        tick_atoms: state.config.contract.units().tick,
        valid_from_ns: now_ns,
        operating_end_ns: end,
        variation: MarkVariation {
            clock: MarkClock::LocalRenewalEstimate { ticks_squared_per_second: rate },
            uncovered_mass: Interval { lower: 0.0, upper: 1.0 },
            uncovered_review_ticks_squared: None,
        },
        receipt_pairs: Vec::new(),
        depth_transitions: Vec::new(),
        price_response: Some(response.clone()),
        price_response_unavailable: None,
    };
    // The disposal depth law learns record by record from the public book:
    // one record a second for the last hour.
    let units = state.config.contract.units().clone();
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mark_ticks = state.official_mark.as_ref().ok_or("no mark")?.price_atoms / units.tick;
    let observations: Vec<mm_core::engine::State> = (0..3600u64).rev().map(|ago| -> Result<mm_core::engine::State> {
        let mut observed = state.clone();
        observed.clock_ns = now_ns - ago * 1_000_000_000;
        if thin {
            let mut side = |sign: i64| -> Vec<mm_core::facts::Level> {
                let total = (5.0 + 395.0 * rng.next() * rng.next()) as i64;
                let levels = 1 + (rng.next() * 20.0) as i64;
                (0..levels).map(|k| mm_core::facts::Level {
                    price: (if sign > 0 { mark_ticks - k } else { mark_ticks + 1 + k }) * units.tick,
                    quantity: (total / levels).max(1) * units.lot,
                }).collect()
            };
            let mut book = mm_core::facts::Book::new(units.clone(), observed.config.maximum_book_levels)?;
            book.snapshot(&mm_core::facts::Snapshot {
                epoch: 1, sequence: 10_000 - ago, receive_ns: observed.clock_ns,
                bids: side(1), asks: side(-1),
                coverage: mm_core::facts::Coverage { bid_floor: mark_ticks - 19, ask_ceiling: mark_ticks + 20 },
            })?;
            observed.book = book;
        } else {
            // The cut's book, as a new update each record.
            observed.book.sequence = 10_000 - ago;
        }
        Ok(observed)
    }).collect::<Result<_>>()?;
    let solver_settings = ContinuationSolverSettings::for_review(authorization, &state.config.contract, 256 << 20)?;
    let rss_before = peak_rss_mib();
    let (terminal, rows_seconds) = learner::exit_rows(&observations, state, model, &through, &funding, Some(rate.midpoint()),
        Some(&response), solver_settings.maximum_solver_work, resource_pressure::check_solver_memory)?;
    eprintln!("exit_value::rows: {:.3} ms, {} rows, peak RSS {:.1} MiB (before {:.1} MiB)",
        rows_seconds * 1e3, terminal.1.len(), peak_rss_mib(), rss_before);
    let inputs = ContinuationInputs {
        official_mark: Ok(mark),
        terminal: Ok((terminal.0.clone(), terminal.1.as_slice())),
        funding: Ok(funding),
        solver: ContinuationSolverSettings::for_review(authorization, &state.config.contract, 256 << 20)?,
    };
    let continuation = state.local_continuation_from_facts(
        model, now_ns, &through, inputs, started, resource_pressure::check_solver_memory,
    )?;
    eprintln!("continuation: {:.1} ms, peak RSS {:.1} MiB", started.elapsed().as_secs_f64() * 1e3, peak_rss_mib());
    let constraints = mm_core::control::reward::OperatingConstraints {
        running_risk: authorization.initial_risk_multiplier,
        resources: vec![0.0; mm_core::control::reward::RESOURCE_DIMENSIONS.len()],
    };
    let refresh_ns = ((authorization.review_seconds * 1e9).ceil() as u64).max(1);
    let valid_until_ns = model.expires_ns.min(continuation.valid_until_ns).min(continuation.operating_end_ns)
        .min(now_ns.saturating_add(refresh_ns.saturating_mul(2)));
    eprintln!("solve budget {:.1} s (model {:.1} s, continuation {:.1} s)", (valid_until_ns - now_ns) as f64 / 2e9, model.expires_ns.saturating_sub(now_ns) as f64 / 1e9, continuation.valid_until_ns.saturating_sub(now_ns) as f64 / 1e9);
    let solve_started = std::time::Instant::now();
    let mut reference_cache = mm_core::control::smdp::ReferenceSolveCache::default();
    let (certified, values) = state.solve_inventory_reference(
        now_ns, model, &continuation, &through, &constraints, authorization.review_seconds,
        valid_until_ns, solve_started, resource_pressure::check_solver_memory, source, true, &mut reference_cache,
    )?;
    eprintln!("reference solve: {:.1} ms, peak RSS {:.1} MiB", solve_started.elapsed().as_secs_f64() * 1e3, peak_rss_mib());
    let mut certified = certified.ok_or("reference solve has no publication certificate")?;
    let mut values = values;
    if let ContinuationApproximation::LocalReview { solve, .. } = &certified.approximation {
        eprintln!("reference solve report: {}", serde_json::to_string(solve).map_err(|error| error.to_string())?);
    }
    // `renewals=N`: the Learner's renewals, each solve from the reference the
    // last one published (its policy, choices and stage measures), at the
    // same cut.
    let renewals: usize = std::env::args().find_map(|word| word.strip_prefix("renewals=").and_then(|n| n.parse().ok())).unwrap_or(2);
    for renewal in 1..=renewals {
        let solve_started = std::time::Instant::now();
        let (next, next_values) = state.solve_inventory_reference(
            now_ns, model, &continuation, &through, &constraints, authorization.review_seconds,
            valid_until_ns, solve_started, resource_pressure::check_solver_memory, Some(&certified), true, &mut reference_cache,
        )?;
        eprintln!("renewal {renewal}: reference solve {:.1} ms, peak RSS {:.1} MiB", solve_started.elapsed().as_secs_f64() * 1e3, peak_rss_mib());
        certified = next.ok_or("renewal solve has no publication certificate")?;
        values = next_values;
        if let ContinuationApproximation::LocalReview { solve, .. } = &certified.approximation {
            eprintln!("renewal {renewal} solve report: {}", serde_json::to_string(solve).map_err(|error| error.to_string())?);
        }
    }
    Ok(ControlSnapshot {
        sha256_cache: Default::default(),
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        model_sha256: model.sha256()?,
        market_scope_sha256: ControlSnapshot::market_scope(model)?,
        authorization_sha256: mm_core::joint::controller::fingerprint(&state.config.mandate)?,
        valuation_cut_sha256: state.working_transition_cut()?,
        published_at_ns: now_ns,
        valid_until_ns,
        expires_ns: model.expires_ns,
        evidence_through: through,
        review_seconds: authorization.review_seconds,
        continuation: std::sync::Arc::new(certified),
        inventory_values: values.into(),
        constraints,
        transport: None,
    })
}

/// The Learner's stationary residual bound of the memory formed from rest
/// (`learner::stationary_memory_bound`, private there), verbatim.
fn stationary_memory_bound(
    law: &mm_core::control::model::MarketLaw,
    through: &mm_core::control::model::Watermark,
    confidence: f64,
    formed_ns: u64,
) -> Result<mm_core::control::model::MemoryInitializationBound> {
    use mm_core::control::model::{MemoryInitializationBound, MemoryResidualMethod};
    use mm_core::joint::controller::fingerprint;
    if !(confidence.is_finite() && confidence > 0.0 && confidence < 1.0) {
        return Err("invalid stationary memory residual confidence".into());
    }
    let branching = law.parameters.integrated()?;
    let (rho, witness) = mm_core::joint::numeric::stability_certificate(
        &branching, 0.0, 10_000,
    )?;
    let baseline_scale = law.parameters.channels.iter().zip(&witness)
        .map(|(channel, weight)| (channel.cap / weight).next_up())
        .fold(0.0f64, f64::max);
    let witness_mass = witness.iter().try_fold(0.0f64, |sum, weight| {
        let total = (sum + weight).next_up();
        total.is_finite().then_some(total).ok_or("stationary Hawkes witness mass overflow")
    })?;
    let subcritical_gap = (1.0 - rho).next_down();
    if !baseline_scale.is_finite() || subcritical_gap <= 0.0 {
        return Err("stationary Hawkes residual is not finitely bounded".into());
    }
    let stationary_rate = ((baseline_scale * witness_mass).next_up() / subcritical_gap).next_up();
    let failure_probability = (1.0 - confidence).next_down();
    let coordinate_count = law.parameters.beta.len() as f64;
    let upper_by_decay = law.parameters.beta.iter().map(|_| {
        let upper = ((stationary_rate * coordinate_count).next_up() / failure_probability).next_up();
        if !upper.is_finite() || upper < 0.0 {
            return Err("stationary Hawkes residual bound overflow".into());
        }
        Ok(upper)
    }).collect::<Result<Vec<_>>>()?;
    let through = through.clone();
    let evidence_sha256 = fingerprint(&(
        "memory-residual-bound-v3",
        MemoryResidualMethod::StationarySubcriticalHawkesMarkov,
        &law.parameters_sha256,
        &through,
        formed_ns,
        formed_ns,
        confidence,
        &upper_by_decay,
    ))?;
    Ok(MemoryInitializationBound {
        evidence_sha256,
        assumption_parameters_sha256: law.parameters_sha256.clone(),
        through,
        formed_from_ns: formed_ns,
        formed_through_ns: formed_ns,
        upper_by_decay,
        confidence,
        method: MemoryResidualMethod::StationarySubcriticalHawkesMarkov,
    })
}

/// Peak resident set of the process so far, MiB (`getrusage`): stages run
/// one after another, so its rise at a stage boundary bounds that stage.
fn peak_rss_mib() -> f64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: getrusage writes only into the zeroed struct passed to it.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return f64::NAN;
    }
    // macOS reports bytes, Linux kilobytes.
    let bytes = if cfg!(target_os = "macos") { usage.ru_maxrss as f64 } else { usage.ru_maxrss as f64 * 1024.0 };
    bytes / (1 << 20) as f64
}

fn de<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Result<T> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

/// Deterministic xorshift64* stream for the synthetic public tape.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
}

/// A two-channel self-exciting aggressor tape (Ogata thinning) with
/// log-normal trade sizes in lots, and a depth-imbalance covariate path.
/// Channel 0 is ConsumeAsk (buy aggressor), 1 is ConsumeBid.
/// Integrated kernel [[a, b], [b, a]] has spectral radius a + b, which must
/// be below one (a subcritical, stationary process); the tape is also capped
/// at `MAXIMUM_EVENTS` so a mistake cannot grow it without bound.
const MAXIMUM_EVENTS: usize = 200_000;

fn synthetic_tape(seconds: f64, rng: &mut Rng) -> Result<(Vec<(f64, usize, i64)>, Vec<(f64, Vec<f64>)>)> {
    let (mu, beta) = (0.8, 1.5);
    let alpha = [[0.35, 0.15], [0.15, 0.35]];
    let radius = alpha[0][0] + alpha[0][1];
    if !(radius < 1.0) {
        return Err(format!("synthetic tape kernel is not subcritical (spectral radius {radius})"));
    }
    let mut h = [0.0_f64; 2];
    let (mut t, mut events) = (0.0_f64, Vec::new());
    loop {
        let bound = 2.0 * mu + h[0] + h[1];
        let wait = -rng.next().ln() / bound;
        let decay = (-beta * wait).exp();
        h = [h[0] * decay, h[1] * decay];
        t += wait;
        if t >= seconds {
            break;
        }
        let rates = [mu + h[0], mu + h[1]];
        let u = rng.next() * bound;
        let channel = if u < rates[0] { 0 } else if u < rates[0] + rates[1] { 1 } else { continue };
        // Log-normal size, median 30 lots (0.30 SOL).
        let normal = (-2.0 * rng.next().ln()).sqrt() * (std::f64::consts::TAU * rng.next()).cos();
        let lots = (30.0 * (1.2 * normal).exp()).round().max(1.0) as i64;
        if events.len() >= MAXIMUM_EVENTS {
            return Err("synthetic tape exceeds its event cap".into());
        }
        events.push((t, channel, lots));
        for (target, row) in alpha.iter().enumerate() {
            h[target] += row[channel] * beta;
        }
    }
    let mut covariates = Vec::new();
    let mut at = 0.0;
    while at < seconds {
        covariates.push((at, vec![2.0 * rng.next() - 1.0]));
        at += 5.0;
    }
    Ok((events, covariates))
}

fn watermark(sequence: u64) -> mm_core::control::model::Watermark {
    mm_core::control::model::Watermark { sequence, chain_sha256: "ab".repeat(32) }
}

fn run() -> Result<()> {
    let decisions = match std::env::args().nth(1) {
        Some(count) => count.parse::<std::num::NonZeroUsize>()
            .map_err(|_| "decisions must be a positive count")?.get(),
        None => 200,
    };
    let words: Vec<String> = std::env::args().skip(3).collect();
    // The cut: 188.5 minutes before a Funding settlement, or 30 minutes
    // with `f30`.
    let now_ns: u64 = if words.iter().any(|word| word == "f30") { 1_796_052_600_000_000_000 } else { 1_796_043_090_000_000_000 };
    let paired = words.iter().any(|word| word == "paired");
    // Inventory at the cut, lots (second argument; flat by default).
    let inventory: i64 = std::env::args().nth(2).map_or(Ok(0), |n| n.parse()).map_err(|_| "inventory must be lots")?;
    // `resting` (third argument): a confirmed bid of 60 lots at the touch and
    // an ask of 60 lots one tick behind its touch, as the Trader keeps them.
    // `inflight`: the same, with a Cancel of the ask sent 29 ms before the
    // cut and not yet answered.
    // `thin`: the disposal depth law learns from thin books (5–400 lots a
    // side in 1–20 levels, a new book each record) instead of this cut's.
    let resting = words.iter().any(|word| word == "resting" || word == "inflight");
    let inflight = words.iter().any(|word| word == "inflight");
    let thickbook = words.iter().any(|word| word == "thickbook");
    let deepqueue = words.iter().any(|word| word == "deepqueue");
    if deepqueue && !resting {
        return Err("deepqueue needs resting".into());
    }
    let deep = resting && words.iter().any(|word| word == "deep");
    let thin = words.iter().any(|word| word == "thin");
    // T, the authorized operating end: 7 days after the start of the
    // mandate. `t1d` and `t1h` place the cut 1 day or 1 hour before it.
    let remaining_ns: u64 = if words.iter().any(|word| word == "t1h") { 3_600 }
        else if words.iter().any(|word| word == "t1d") { 86_400 } else { 7 * 86_400 } * 1_000_000_000;
    let expires_ns = now_ns + remaining_ns;
    let config = config(expires_ns)?;
    let mut state = mm_core::engine::State::new(config)?;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    // Market law: the production public fit (two aggressor channels, the
    // deployment trade-size edges, one depth-imbalance covariate) on the
    // synthetic tape.
    let train_seconds = 3600.0;
    let origin_ns = now_ns - (train_seconds * 1e9) as u64 - 60_000_000_000;
    let (events, covariates) = synthetic_tape(train_seconds, &mut rng)?;
    eprintln!("start: peak RSS {:.1} MiB", peak_rss_mib());
    let fit_started = std::time::Instant::now();
    let fit = mm_core::joint::fitting::fit_hawkes(&mm_core::joint::fitting::HawkesRequest {
        kinds: vec![mm_core::joint::hawkes::EventKind::ConsumeAsk, mm_core::joint::hawkes::EventKind::ConsumeBid],
        windows: vec![mm_core::joint::fitting::EventWindow {
            start: 0.0, end: train_seconds, events: events.clone(), warmup: Vec::new(), covariates,
        }],
        mark_edges: vec![2, 4, 8, 16, 32, 64, 128, 256],
        cap_multiple: 10.0,
        options: mm_core::joint::numeric::FitOptions {
            iterations: 400, initial_step: 0.5, parameter_tolerance: 1e-6, objective_tolerance: 1e-9,
        },
        time_resolution: 1e-3,
        covariates: 1,
        execution_latency: 0.02,
    })?;
    let parameters = fit.parameters.ok_or_else(|| format!("public fit refused: {} {}", fit.status, fit.note))?;
    eprintln!("public fit: {} events, {:.1} s, beta {:?}", events.len(), fit_started.elapsed().as_secs_f64(), parameters.beta);
    let market = mm_core::control::model::MarketLaw {
        time_origin_ns: origin_ns,
        instrument: "SOLUSDC".into(),
        parameters_sha256: mm_core::joint::controller::fingerprint(&parameters)?,
        parameters,
        features: vec![
            mm_core::control::model::MarketFeature::Intercept,
            mm_core::control::model::MarketFeature::DepthImbalance { levels: 5 },
        ],
        trained_through: watermark(1),
        qualification: None,
        memory_initialization: None,
        memory_initialization_bound: None,
    };
    let formed_ns = now_ns - 600_000_000_000;
    let mut market = market;
    market.memory_initialization_bound = Some(stationary_memory_bound(&market, &watermark(1), 0.99, formed_ns)?);

    // Execution law in the shape #638's Learner publishes once it has run a
    // while (an explicit hypothesis, not a cold start): the order-entry
    // channel's 2000 round trips, 3 ms plus an exponential of mean 12 ms,
    // timeout 300 ms; 2000 own answers per operation at hazard ratio one;
    // Post and Amend rejection share 0.02, no Amend termination, no Cancel
    // ever refused. R thinned at 1/⌈√4000⌉ like `CommandCalibration::clock`.
    use mm_core::control::model::{CommandLawBasis, CommandLawSource, ConfirmationLatencyPoint as P, ShareSource};
    let step = 1.0 / (4000.0_f64).sqrt().ceil();
    let clock: Vec<P> = {
        let mut points = Vec::new();
        let mut level = step;
        while level < 1.0 - 1e-12 {
            // The round trip is 3 ms plus an exponential of mean 12 ms: the
            // mean and the variance of the mass between two levels are the
            // exponential's between their quantiles a < b,
            // E[x^n; a < x ≤ b] from Γ(n + 1, ·) in closed form.
            let (mean, scale) = (0.012_f64, 0.003_f64);
            let (a, b) = (-mean * (1.0 - (level - step).max(0.0)).ln(), -mean * (1.0 - level).ln());
            let (sa, sb) = ((-a / mean).exp(), (-b / mean).exp());
            let first = ((a + mean) * sa - (b + mean) * sb) / (sa - sb);
            let second = ((a * a + 2.0 * mean * a + 2.0 * mean * mean) * sa - (b * b + 2.0 * mean * b + 2.0 * mean * mean) * sb) / (sa - sb);
            points.push(P { seconds: scale + b, point: level, mean_seconds: scale + first, variance: (second - first * first).max(0.0) });
            level += step;
        }
        // Past the last level: the exponential's tail, all of it by the
        // timeout (its mass past 300 ms is below 1e-10 of the whole).
        let from = points.last().map_or(0.003, |point: &P| point.seconds);
        points.push(P { seconds: 0.3, point: 1.0, mean_seconds: from + 0.012, variance: 0.012 * 0.012 });
        points
    };
    let scaled = |share: f64| -> Vec<P> { clock.iter().map(|p| P { point: share * p.point, ..p.clone() }).collect() };
    let shares = [(0.02, None), (0.0, None), (0.02, Some(0.0))];
    let basis = |operation: usize| CommandLawBasis {
        source: CommandLawSource::CalibratedChannelResponseClock,
        channel_samples: 2000, own_samples: 2000, hazard_ratio: 1.0, local_samples: 0,
        outcome_share_known: true,
        rejection_share: Some(shares[operation].0), termination_share: shares[operation].1,
        rejection_source: ShareSource::OwnAnswers,
    };
    let confirmation = mm_core::control::model::ConfirmationLatencyLaw {
        operations: [scaled(0.98), scaled(1.0), scaled(0.98)],
        answered: [clock.clone(), clock.clone(), clock.clone()],
        direct_answered: [clock.clone(), clock.clone(), clock.clone()],
        direct_thinning: [step; 3],
        direct_resolution: [0.0; 3],
        cancel_gone: Some(clock.clone()),
        request_timeout_seconds: Some(0.3),
        basis: [basis(0), basis(1), basis(2)],
        amend_terminated: Some(scaled(0.0)),
        rejected: [Some(scaled(0.02)), Some(scaled(0.0)), Some(scaled(0.02))],
        thinning: [step; 4],
        resolution: [0.0; 4],
        answered_tail_seconds: [Some(0.315); 3],
    };
    confirmation.validate()?;
    let information = mm_core::control::model::CalibrationInformation {
        prior_information: 1.0, prior_vector: 0.0, information: 1.0, vector: 0.0, forgetting_per_second: 0.0, labels: 0,
    };
    let execution = mm_core::control::model::ExecutionLaw {
        // Lots ahead leaving without a trade: 0.02 per displayed lot and
        // second, uniform allocation ahead of own orders.
        queue_removal: Some(mm_core::control::model::QueueRemovalLaw {
            per_lot_second: [0.02, 0.02],
            ahead_odds: 1.0,
            evidence: mm_core::control::model::QueueRemovalEvidence {
                entry_cohorts: Default::default(),
                removed_lots: [6_000_000.0, 6_000_000.0], lot_seconds: [300_000_000.0, 300_000_000.0],
                reached_generations: 300, unreached_generations: 100,
                // θ = ln ω = 0 (uniform allocation) from 300 informative generations.
                informative_generations: 300, odds_score: 0.0, odds_information: 100.0,
                information,
            },
        }),
        confirmation_latency: Some(confirmation),
        fill_price_residual: mm_core::control::model::FillPriceResidualLaw { ticks: [0.0, 0.0], information: [information, information] },
        fee_residual: mm_core::control::model::FeeResidualLaw::ZERO,
        evidence: mm_core::control::model::ExecutionEvidence {
            attempts: 2000, fills: 300, partial_fills: 80, cancels: 1500, rejections: 40,
            exposure_seconds: 20_000.0, touch_shifts: [6000, 6000], touch_shift_up: [3000, 3000],
            touch_exposure_seconds: 15_000.0, tracked_orders: 2000, through: watermark(1),
        },
    };
    let units = state.config.contract.units().clone();
    let maximum_lots = state.config.contract.limits.max_quantity / units.lot;
    let support = mm_core::control::model::MarketSupport {
        minimum_spread_ticks: 1,
        maximum_spread_ticks: state.config.contract.limits.max_price / units.tick,
        minimum_mark_ticks: 1,
        maximum_mark_ticks: state.config.contract.limits.max_price / units.tick,
        maximum_market_age_ns: 3_000_000_000,
        maximum_order_lots: maximum_lots,
        maximum_inventory_lots: maximum_lots,
    };
    let model = mm_core::control::model::Model::new(
        mm_core::joint::controller::fingerprint(&state.config.contract)?, market, execution, support, expires_ns, watermark(1),
    );
    model.validate()?;
    // The support exactly as the deployment derives it: never lowered here,
    // so a structure sized by it shows its real footprint.
    if model.support.maximum_inventory_lots != VENUE_MAX_QUANTITY_ATOMS / units.lot
        || model.support.maximum_order_lots != VENUE_MAX_QUANTITY_ATOMS / units.lot
    {
        return Err("bench model support differs from the venue maximum quantity".into());
    }
    let model_sha256 = model.sha256()?;

    // Public facts at the cut: SOL ~72.34, one-tick spread, 20 levels of
    // depth a side, the tape replayed into the memory.
    let mark_ticks = 7234_i64;
    let mut book = mm_core::facts::Book::new(units.clone(), state.config.maximum_book_levels)?;
    // Lots of 0.01 SOL: about 15 SOL at the touch, thickening with depth.
    let level = |price: i64, k: i64| mm_core::facts::Level { price, quantity: 1_500 + 400 * k + (k * k) % 7 * 100 };
    book.snapshot(&mm_core::facts::Snapshot {
        epoch: 1, sequence: 1, receive_ns: now_ns - 1_000_000,
        bids: (0..20).map(|k| level(mark_ticks - k, k)).collect(),
        asks: (0..20).map(|k| level(mark_ticks + 1 + k, k)).collect(),
        coverage: mm_core::facts::Coverage { bid_floor: mark_ticks - 19, ask_ceiling: mark_ticks + 20 },
    })?;
    state.book = book;
    state.official_mark = Some(mm_core::facts::OfficialMark::from_venue(
        i128::from(mark_ticks) * 10_000 + 4_567, 6, units.price_decimals, now_ns - 2_000_000,
    )?);
    let mut market_state = mm_core::control::market::MarketState::new(&model, model_sha256.clone(), origin_ns + 60_000_000_000)?;
    // The last ten minutes of the tape, shifted to end at the cut.
    let shift = now_ns as f64 / 1e9 - train_seconds;
    let (tail, _) = synthetic_tape(600.0, &mut rng)?;
    for (index, &(t, channel, lots)) in tail.iter().enumerate() {
        let receive_ns = ((shift + train_seconds - 600.0 + t) * 1e9) as u64;
        let trade = mm_core::facts::PublicTrade {
            trade_id: index as u64 + 1, side: if channel == 0 { 1 } else { -1 },
            price: (mark_ticks + i64::from(channel == 0)) * units.tick, quantity: lots * units.lot,
            normal_quantity: None, receive_ns, trade_ids: None,
        };
        market_state.observe_trade(&model.market, &trade, units.lot)?;
        state.last_public_trade = Some(trade);
    }
    market_state.advance(&model.market, now_ns)?;
    market_state.observe_book(&model.market, &state.book, &Default::default(), None)?;
    state.model_since_ns = Some(formed_ns);
    state.model = Some(std::sync::Arc::new(model));
    state.market = Some(std::sync::Arc::new(market_state));
    state.clock_ns = now_ns;

    // Account: 50 USDC isolated equity, flat and reconciled at the cut.
    let money = 10_i128.pow(u32::from(state.config.contract.money_decimals));
    state.health = Some(mm_core::engine::AccountHealth {
        observed_ns: now_ns - 5_000_000, valid_until_ns: now_ns + 30_000_000_000,
        mark_price: mark_ticks * units.tick, equity: 50 * money, free_margin: 50 * money,
        position_equity: None, reconciled_position: inventory * units.lot, facts_version: 1,
        public_valid_until_ns: now_ns + 30_000_000_000, private_valid_until_ns: now_ns + 30_000_000_000,
        transport_valid_until_ns: now_ns + 30_000_000_000, book_epoch: 1, book_sequence: 1,
    });
    state.ledger.position = inventory * units.lot;
    // Opened at the cut's mark: no realized cash, no missing fees.
    state.ledger.cash_product_atoms = -i128::from(inventory * units.lot) * i128::from(mark_ticks * units.tick);
    state.position_confirmed = true;
    // The deadman's account health at the same cut.
    state.safety.clock_ms = now_ns / 1_000_000;
    state.safety.health = Some(mm_core::safety::Health {
        observed_at_ms: now_ns / 1_000_000 - 5, public_valid_until_ms: now_ns / 1_000_000 + 30_000,
        private_valid_until_ms: now_ns / 1_000_000 + 30_000, account_valid_until_ms: now_ns / 1_000_000 + 30_000,
        transport_valid_until_ms: now_ns / 1_000_000 + 30_000, book_epoch: 1, book_sequence: 1,
        mark: mark_ticks * units.tick, rules_version: state.config.contract.identity.rules_version,
        isolated_equity: 50 * money, maintenance_and_exit: 0, free_margin: 50 * money,
    });
    if resting {
        let orders = [(1_u64, 1_i8, mark_ticks), (2, -1, mark_ticks + if deep { 16 } else { 2 })];
        let mut beliefs = std::collections::BTreeMap::new();
        for (id, side, price_ticks) in orders {
            let managed: mm_core::engine::ManagedOrder = de(json!({
                "order": { "side": side, "total": 60, "filled": 0, "terminal": false,
                    "pending": if inflight && side < 0 { "Cancel" } else { "None" }, "trades": {} },
                "generation": 1, "price": price_ticks * units.tick, "reduce_only": false,
            }))?;
            state.orders.insert(id, managed);
            let level = state.book.bids.get(&(price_ticks * units.tick)).or(state.book.asks.get(&(price_ticks * units.tick)))
                .copied().ok_or("resting order outside the book")?;
            let level_lots = if deepqueue && side > 0 { 3_000 } else { level / units.lot - 60 };
            beliefs.insert(mm_core::joint::control::OrderKey { id, generation: 1 }, mm_core::control::execution::OrderBelief {
                order_id: id, generation: 1, side, price_ticks, remaining_lots: 60,
                queue_ahead_lots: Some(mm_core::control::interval::Interval { lower: 0.4 * level_lots as f64, upper: level_lots as f64 }),
                same_level_ahead_lots: Some(level_lots), conditioned_effect_ms: None,
                // A belief spread uniformly over 0.4–1 of the level ahead.
                queue_ahead: Some(de(json!({ "atoms": (0..20).map(|k| {
                    let lots = (level_lots as f64 * (0.4 + 0.6 * f64::from(k) / 19.0)).round() as i64;
                    (lots, 1.0 / 20.0)
                }).collect::<Vec<_>>() }))?),
                queue_track: None, queue_entry: None, amend_entry: None, queue_entering: false,
                filled_lots: 0, resting: true,
                command_pending: inflight && side < 0, reduce_only: false,
            });
        }
        state.execution.orders = std::sync::Arc::new(beliefs);
        if inflight {
            state.commands.insert(3, mm_core::engine::Intent {
                decision_certificate: None,
                command: mm_core::joint::control::Command {
                    id: 3, after_ack: Vec::new(),
                    action: mm_core::joint::control::Action::Cancel { key: mm_core::joint::control::OrderKey { id: 2, generation: 1 } },
                },
                status: mm_core::engine::CommandStatus::Attempted,
                created_ns: now_ns - 31_000_000, attempted_ns: Some(now_ns - 30_000_000), sent_ns: Some(now_ns - 29_000_000),
                expires_ns: now_ns + 5_000_000_000, rule_version: state.config.contract.identity.rules_version,
                account_version: 1, resolved_evidence: None, receipt: None, request_serial: None,
                previous_price: None, economic_cancel_filled: None, prepared_working_cut: None,
            });
        }
    }
    eprintln!("initial halts cleared by the reconciled account: {:?}", state.halted);
    state.halted.clear();
    // Funding every 8 hours on the UTC grid, forecast at 0.01 %, with the
    // venue's adjusted rate floor and cap (±0.3 %, 1e-18 scale), and the
    // official clock proof that maps it.
    let now_ms = now_ns / 1_000_000;
    let period_ms = 8 * 3_600_000;
    let next_funding_ms = (now_ms / period_ms + 1) * period_ms;
    state.funding_forecast = Some(mm_core::facts::FundingForecast {
        rate_atoms: 100, rate_scale: 6, next_funding_ms,
        event_ms: now_ms - 1_000, receive_ns: now_ns - 1_000_000_000,
    });
    state.funding_history = Some(mm_core::facts::FundingHistory {
        adjusted_interval_ms: None,
        adjusted_rate_bounds: Some((-3_000_000_000_000_000, 3_000_000_000_000_000)),
        since_ms: now_ms - 30 * 86_400_000, requested_end_ms: now_ms,
        complete: true,
        regular: Some(mm_core::facts::FundingRateRange { settlements: 90, minimum_rate_atoms: -100_000_000_000_000, maximum_rate_atoms: 300_000_000_000_000 }),
        special: None,
        latest_regular: Some(mm_core::facts::FundingSettlementObservation { settlement_ms: next_funding_ms - period_ms, rate_atoms: 100_000_000_000_000, mark_price_18: None }),
    });
    // The latest venue request counter: 20 orders used in the current
    // 10 s window, at a server time just before the cut.
    // The protective plan's footprint (`Event::ProtectRequests`): cancel
    // both sides and one reduction.
    state.requests.budget.protect([("x-mbx-order-count-10s".to_owned(), 3_u64), ("x-mbx-order-count-1m".to_owned(), 3), ("x-mbx-used-weight-1m".to_owned(), 20)].into())?;
    state.requests.budget.latest_server_lower_ms = now_ms - 50;
    state.requests.budget.observe(
        mm_core::request_budget::TimeRange { lower_ms: now_ms - 50, upper_ms: now_ms - 40 },
        &[("x-mbx-order-count-10s".to_owned(), 20_u64), ("x-mbx-order-count-1m".to_owned(), 90), ("x-mbx-used-weight-1m".to_owned(), 300)].into(), None,
    )?;
    state.authority_sources.insert("/fapi/v1/exchangeInfo".into(), mm_core::input::AuthorityObservation {
        request_started_ns: None,
        endpoint: "/fapi/v1/exchangeInfo".into(), evidence_hash: "ef".repeat(32),
        contract_sha256: mm_core::joint::controller::fingerprint(&state.config.contract)?,
        receive_ns: now_ns - 60_000_000_000, wall_time_ns: Some(now_ns - 60_000_000_000),
        valid_until_ns: Some(now_ns + 600_000_000_000), clock_offset_ms: None,
        accounting_time_policy: None, rate_limits: venue_limits(),
    });
    state.authority_sources.insert("/fapi/v1/time".into(), mm_core::input::AuthorityObservation {
        request_started_ns: None,
        endpoint: "/fapi/v1/time".into(), evidence_hash: "cd".repeat(32),
        contract_sha256: mm_core::joint::controller::fingerprint(&state.config.contract)?,
        // The Trader's clock proof: valid for its check interval (300 s)
        // plus admission and timeout after the request (`clock_check.rs`).
        receive_ns: now_ns - 1_000_000_000, wall_time_ns: Some(now_ns - 1_000_000_000),
        valid_until_ns: Some(now_ns - 1_000_000_000 + (900_000 + 400 + 300) * 1_000_000), clock_offset_ms: Some((-5, 5)),
        accounting_time_policy: Some(mm_core::input::AccountingTimePolicy { uncertainty_ms: 50, admission_ms: 400, timeout_ms: 300 }),
        rate_limits: Default::default(),
    });
    // The control snapshot, by the production Learner path at this cut.
    let state = verified(&state, None)?;
    let snapshot = control_snapshot(&state, now_ns, &tail, thin, paired, None)?;
    // The snapshot as the Learner publishes it: encoded once on its thread
    // (`Encoded::of`) and written to the WAL at each renewal.
    let before = peak_rss_mib();
    let encoding_started = std::time::Instant::now();
    let encoded = mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?;
    eprintln!("snapshot encoding: {} bytes in {:.2} ms, peak RSS {:.1} MiB (before {before:.1} MiB); covered {:.1} s",
        encoded.json().len(), encoding_started.elapsed().as_secs_f64() * 1e3, peak_rss_mib(),
        encoded.active_valid_until_ns().saturating_sub(now_ns) as f64 / 1e9);
    let snapshot = std::sync::Arc::clone(encoded.value());
    drop(encoded);
    let snapshot = std::sync::Arc::unwrap_or_clone(snapshot);
    // `thickbook`: the book of the decisions, thicker at the two best levels
    // of each side than the one the continuation was published on.
    let state = if thickbook {
        let mut thick = state.clone();
        // A depth update of the same book: the two best levels of each side.
        let thicker = |price: i64| vec![
            mm_core::facts::Level { price, quantity: 3_000 },
            mm_core::facts::Level { price: price + if price > mark_ticks { 1 } else { -1 }, quantity: 2_100 },
        ];
        let delta = mm_core::facts::Delta {
            epoch: thick.book.epoch, parent_sequence: thick.book.sequence, sequence: thick.book.sequence + 1,
            receive_ns: now_ns - 500_000, bids: thicker(mark_ticks), asks: thicker(mark_ticks + 1),
        };
        thick.book.delta(&delta)?;
        thick
    } else {
        state
    };
    let published = std::sync::Arc::clone(&snapshot.continuation);
    let state = verified(&state, Some(snapshot))?;
    if deep {
        // #689 B1 end to end: register (a decision), solve in the
        // background (the Learner's serving round), read (the next
        // decision), and carry to the law that replaces this one.
        let queue_law = |continuation: &mm_core::control::snapshot::LocalContinuation| match &continuation.approximation {
            mm_core::control::snapshot::ContinuationApproximation::LocalReview { queue_law: Some(law), .. } => Some(std::sync::Arc::clone(law)),
            _ => None,
        };
        let law = queue_law(&published).ok_or("deep: the reference publishes no queue law")?;
        let covered_before = law.covered_positions();
        let first = state.decide(now_ns, resource_pressure::check_solver_memory);
        let requested = law.requested_positions();
        let pending = mm_core::engine::State::queue_cover_requested(&published);
        // `decide` returns a record also for a decision that is Unknown:
        // the choice says which. The free ask's own queue lies past the
        // held table and its solve is owed, so the decision waits (Unknown,
        // no command) and values nothing in place of the missing positions.
        let first = first?;
        let choice = format!("{:?}", first.decision.choice);
        eprintln!("deep: covered {covered_before:?}, the decision chose {choice} and registered {requested:?} (pending {pending})");
        if !choice.contains("past the held queue continuation") || first.decision.live_scan.is_some() {
            return Err(format!("deep: the decision did not wait for the order past the held table: {choice}"));
        }
        if !pending || requested.iter().zip(covered_before.unwrap_or([0, 0])).all(|(asked, covered)| *asked <= covered) {
            return Err("deep: the decision registered no position past the held table".into());
        }
        let model = state.model.as_deref().ok_or("no model")?;
        let solved = state.solve_requested_queue_cover(now_ns, model, &published, std::time::Instant::now(), resource_pressure::check_solver_memory)?;
        let covered = law.covered_positions().ok_or("deep: no held table after the cover solve")?;
        eprintln!("deep: background solve {solved}, covered {covered:?}, pending {}", mm_core::engine::State::queue_cover_requested(&published));
        if (0..2).any(|side| covered[side] < requested[side]) || mm_core::engine::State::queue_cover_requested(&published) {
            return Err("deep: the background solve does not cover the registered positions".into());
        }
        let again = state.decide(now_ns, resource_pressure::check_solver_memory)?;
        eprintln!("deep: the next decision reads them: choice {:?}, {} omissions", again.decision.choice, again.decision.omissions.len());
        let renewed = control_snapshot(&state, now_ns, &tail, thin, paired, Some(&published))?;
        let replaced = queue_law(&renewed.continuation).ok_or("deep: the renewed reference publishes no queue law")?;
        let carried = replaced.covered_positions().ok_or("deep: the replacing law holds no table")?;
        eprintln!("deep: the replacing law asks {:?} and covers {carried:?} from the start", replaced.requested_positions());
        if (0..2).any(|side| carried[side] < requested[side]) {
            return Err("deep: the replacing law drops the registered positions".into());
        }
    }
    let first = state.decide(now_ns, resource_pressure::check_solver_memory)?;
    let mut reasons: std::collections::BTreeMap<String, usize> = Default::default();
    for omission in &first.decision.omissions {
        *reasons.entry(omission.reason()).or_default() += 1;
    }
    eprintln!("choice {:?}; omissions by reason: {reasons:?}; peak RSS {:.1} MiB", first.decision.choice, peak_rss_mib());
    // The Learner's stage between two cuts (`learner.rs`): the decision
    // reads the held queue continuation and solves nothing; the positions
    // it named are solved here, off the decision, and the next cut reads
    // them. The timed decisions below follow it, as in production.
    let control = state.control.clone().ok_or("no control snapshot")?;
    let past_held = "past the held queue continuation";
    if thickbook || deepqueue {
        // Past the held table the first decision solved nothing (what it
        // named is still owed) and reported what it left out.
        if !mm_core::engine::State::queue_cover_requested(&control.continuation) {
            return Err("check failed: the first decision left no queue cover owed (it solved it, or named none)".into());
        }
        let choice = format!("{:?}", first.decision.choice);
        if deepqueue {
            if !choice.contains(past_held) {
                return Err(format!("check failed: the order past the held table did not leave the decision waiting: {choice}"));
            }
        } else {
            let scan = first.decision.live_scan.ok_or("check failed: no live scan")?;
            let status = first.decision.live_status.ok_or("check failed: no live status")?;
            eprintln!("past the held table: {} prices uncovered, {} capped, labels {status:?}", scan.prices_uncovered, scan.prices_support_capped);
            if scan.prices_uncovered == 0 || scan.prices_support_capped == 0 || !status.search_incomplete || status.no_positive_edge
                || status.model_unidentified && scan.prices_unknown == 0 && scan.cross_class_skipped == 0
            {
                return Err("check failed: rows past the held table are not reported as uncovered and capped under search_incomplete".into());
            }
        }
    }
    if mm_core::engine::State::queue_cover_requested(&control.continuation) {
        let solving = std::time::Instant::now();
        let solved = state.solve_requested_queue_cover(
            now_ns, state.model.as_deref().ok_or("no model")?, &control.continuation, solving, resource_pressure::check_solver_memory,
        )?;
        eprintln!("queue cover requested by the first decision: solved {solved} off the decision in {:.1} ms, peak RSS {:.1} MiB",
            solving.elapsed().as_secs_f64() * 1e3, peak_rss_mib());
        let second = state.decide(now_ns, resource_pressure::check_solver_memory)?;
        let mut reasons: std::collections::BTreeMap<String, usize> = Default::default();
        for omission in &second.decision.omissions {
            *reasons.entry(omission.reason()).or_default() += 1;
        }
        eprintln!("after the cover solve: choice {:?}; omissions by reason: {reasons:?}", second.decision.choice);
        if thickbook || deepqueue {
            // The next decision reads what the solve left with the law.
            if !solved || mm_core::engine::State::queue_cover_requested(&control.continuation) {
                return Err("check failed: the requested queue cover was not solved off the decision".into());
            }
            if format!("{:?}", second.decision.choice).contains(past_held) {
                return Err("check failed: the decision after the cover solve still waits for it".into());
            }
            if thickbook {
                let scan = second.decision.live_scan.ok_or("check failed: no live scan after the cover solve")?;
                eprintln!("after the cover solve: {} prices uncovered, {} capped, {} valued", scan.prices_uncovered, scan.prices_support_capped, scan.prices_valued);
                let before = first.decision.live_scan.ok_or("check failed: no live scan")?;
                if scan.prices_uncovered != 0 || scan.prices_valued <= before.prices_valued {
                    return Err("check failed: the decision after the cover solve does not value the rows it had left out".into());
                }
            }
        }
    }
    // Every line `queue continuation:` after this one is a solve on the
    // decision's own thread: there must be none.
    eprintln!("timed decisions begin; queue cover still requested: {}", mm_core::engine::State::queue_cover_requested(&control.continuation));
    let mut samples = Vec::with_capacity(decisions);
    for _ in 0..decisions {
        let started = std::time::Instant::now();
        let record = state.decide(now_ns, resource_pressure::check_solver_memory)?;
        samples.push(started.elapsed().as_secs_f64() * 1e3);
        std::hint::black_box(record);
    }
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
    println!("decide x{decisions}: p50 {:.3} ms, p90 {:.3} ms, p99 {:.3} ms, max {:.3} ms",
        at(0.5), at(0.9), at(0.99), at(1.0));
    Ok(())
}
