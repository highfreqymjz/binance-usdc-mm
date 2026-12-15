//! Deterministic algebraic witness. Only the fixture inputs and terminal
//! continuation are stipulated. All mark, service and cash code is live code.
use super::*;
use crate::{
    contracts::*,
    control::{
        condition::{ConditionLeaf, ConditionLeaves, condition_rows},
        model::*,
    },
    joint::{
        controller::Identity,
        hawkes::{Channel, EventKind, MarkBin, MarkLaw, Parameters},
        response::{AlignedTradeMark, JointQuantityImpact},
    },
};

fn contract(fee: i64) -> Contract {
    Contract {
        identity: Identity {
            venue: "test".into(),
            account: "test".into(),
            instrument: "test".into(),
            settlement_currency: "USD".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        },
        limits: crate::rules::LimitRules {
            symbol: "test".into(),
            version: 1,
            units: crate::Units {
                price_decimals: 0,
                quantity_decimals: 0,
                tick: 1,
                lot: 1,
            },
            min_price: 1,
            max_price: 1000,
            min_quantity: 1,
            max_quantity: 1000,
            min_notional_product_atoms: 1,
        },
        market_limits: None,
        multiplier_numerator: 1,
        multiplier_denominator: 1,
        money_decimals: 8,
        capabilities: Capabilities {
            post_only: true,
            cancel: true,
            amend_loses_priority: true,
            reduce_only_limit: false,
            reduce_only_market: false,
        },
        account_policy: AccountPolicy {
            leverage: 1,
            margin_mode: MarginMode::Isolated,
            position_mode: PositionMode::OneWay,
            auto_add_margin: false,
        },
        maintenance: vec![crate::risk::Bracket {
            floor: 0,
            cap: 10i128.pow(16),
            rate_numerator: 1,
            rate_denominator: 100,
            cumulative: 0,
        }],
        liquidation_fee_18: Some(0),
        price_band: None,
        fee_schedule: Some(FeeSchedule {
            venue: "test".into(),
            account: "test".into(),
            instrument: "test".into(),
            source: "test".into(),
            version: 1,
            effective_ms: 1,
            expires_ms: None,
            maker_fee_millibp: fee,
            taker_fee_millibp: 0,
            fee_currency: "USD".into(),
            eligible: true,
            rounding_scale: 8,
        }),
    }
}

fn class(bid: i64, offset: i64) -> JointQuantityImpact {
    let m = AlignedTradeMark {
        total_lots: 1,
        ordinary_lots: Some(1),
        price_offset_ticks: offset,
        bid_change_ticks: bid,
        ask_change_ticks: 0,
        touch_quantities: None,
    };
    let jump = bid as f64 / 2.;
    JointQuantityImpact {
        total_lower_lots: 1,
        total_upper_lots: Some(1),
        ordinary_lower_lots: Some(1),
        ordinary_upper_lots: Some(1),
        weight: 1.,
        tilt: vec![],
        excitation_strength: 0.5,
        jump_weight: 1.,
        jump_ticks: jump,
        jump_ticks_squared: jump * jump,
        touch_weight: 1.,
        touch_changed_weight: f64::from(bid != 0),
        aligned_marks: vec![(m, 1.)],
        quantity_weights: vec![(1, 1.)],
        unresolved_quantity_weight: 0.,
    }
}

pub(crate) fn witness<T>(
    good: f64,
    tail: f64,
    ahead: u64,
    fee: i64,
    pending: bool,
    read: impl FnOnce(&Contract, ModelState, &ProductionLaw<'_>) -> T,
) -> T {
    let contract = contract(fee);
    contract.validate().unwrap();
    // Hold parameters fixed. Exchange only the initial Hawkes memories.
    // Integral of 1 + h exp(-t)/4 on [0,1] equals the requested intensity.
    let memory = [10. - good, good]
        .map(|rate| vec![4. * (rate - 1.) / -(-1_f64).exp_m1()])
        .to_vec();
    let offset = i64::from(pending);
    let channels = [EventKind::ConsumeBid, EventKind::ConsumeAsk]
        .into_iter()
        .map(|kind| Channel {
            kind,
            cap: 2.,
            weights: vec![0.],
            mark_scale: 1.,
            marks: MarkLaw {
                bins: vec![MarkBin {
                    lower: 1,
                    upper: 1,
                    offset: if kind == EventKind::ConsumeBid {
                        -offset
                    } else {
                        offset
                    },
                    probability: 1. - tail,
                }],
                tail_start: 2,
                tail_probability: tail,
                tail_success: 0.5,
                tail_offset: 0,
                fit_events: 8.,
                fit_tail_events: 8. * tail,
            },
        })
        .collect();
    let market = Parameters {
        packet_sizes: vec![(1, 1)],
        shared_direction: 0.,
        beta: vec![1.],
        excitation: vec![vec![vec![0.25], vec![0.]], vec![vec![0.], vec![0.25]]],
        channels,
    };
    let mut leaves = ConditionLeaves {
        leaves: vec![ConditionLeaf {
            lower: vec![f64::NEG_INFINITY; 2],
            upper: vec![f64::INFINITY; 2],
            points: vec![],
        }],
        stays: Arc::new(vec![ConditionExposurePoint {
            memory,
            features: vec![1.],
            seconds: 1.,
            events: vec![0, 0],
        }]),
    };
    let mut work = 1_000_000usize;
    leaves.segment(&market, &mut work).unwrap();
    let condition = condition_rows(&leaves, &market, &mut work).unwrap();
    let ConditionRow::Built { channel_rates, .. } = &condition[0] else {
        panic!("missing rates")
    };
    for (actual, expected) in channel_rates.iter().zip([10. - good, good]) {
        assert!((actual - expected).abs() < 1e-13);
    }
    if tail > 0. {
        market.validate(0.01, 64).unwrap();
    }
    use crate::joint::response::{EventImpact, QuantityImpact};
    let groups = [class(-4, -offset), class(0, offset)];
    let response = PriceResponse::new(
        crate::joint::controller::fingerprint(&market).unwrap(),
        groups
            .iter()
            .map(|m| EventImpact {
                weight: 1.,
                excitation_strength: 0.5,
                jump_weight: 1.,
                effective_jump_events: 1.,
                jump_ticks: m.jump_ticks,
                jump_ticks_squared: m.jump_ticks_squared,
                shared_node_weight: 1.,
                class_forecast_weight: 0.,
                class_log_likelihood: 0.,
                class_frequency_log_likelihood: 0.,
            })
            .collect(),
        groups
            .iter()
            .map(|m| {
                vec![QuantityImpact {
                    lower_lots: 1,
                    weight: 1.,
                    tilt: vec![],
                    mean_lots: 1.,
                    excitation_strength: 0.5,
                    jump_weight: 1.,
                    effective_jump_events: 1.,
                    jump_ticks: m.jump_ticks,
                    jump_ticks_squared: m.jump_ticks_squared,
                    touch_weight: 1.,
                    touch_changed_weight: m.touch_changed_weight,
                    forecast_weight: 0.,
                    forecast_error_ticks: 0.,
                    forecast_error_ticks_squared: 0.,
                }]
            })
            .collect(),
        groups.into_iter().map(|m| vec![m]).collect(),
        1.,
    )
    .unwrap();
    let queue = QueueRemovalLaw {
        per_lot_second: [0.; 2],
        ahead_odds: 1.,
        evidence: QueueRemovalEvidence {
            entry_cohorts: Arc::from([]),
            removed_lots: [0.; 2],
            lot_seconds: [1.; 2],
            added_lots: [0.; 2],
            level_seconds: [1.; 2],
            depth: Default::default(),
            reached_generations: 0,
            unreached_generations: 0,
            informative_generations: 0,
            odds_score: 0.,
            odds_information: 0.,
            information: CalibrationInformation {
                prior_information: 1.,
                prior_vector: 0.,
                information: 0.,
                vector: 0.,
                forgetting_per_second: 0.,
                labels: 0,
            },
        },
    };
    let growth = PriceGrowth {
        basis: 0,
        sweep_atoms: 0,
        step_atoms: 5,
        packet: None,
        answer_step: 1,
        max_service: Some(1),
        side_rate: [10. - good, good],
        static_print: false,
        shift_rate: 0.,
        answer_rate: 0.,
        reduction_rate: 0.,
        rate: 10.,
    };
    let law = ProductionLaw {
        condition: &condition,
        response: &response,
        market: &market,
        aggressor: &[-1, 1],
        growth: Some(growth),
        translation: None,
        shift: &Ok(ShiftLaw {
            rate: 0.,
            marks: vec![([0, 1], 1.)],
        }),
        mark: &Ok(MarkUpdateLaw {
            rate: 0.,
            bases: vec![(0, 1.)],
        }),
        tick_atoms: 1,
        queue: Some(&queue),
        service: &ConditionalServiceLaw {
            rows: vec![],
            public: None,
        },
        phases: &[
            Ok(PhaseLaw {
                immediate: [0.; 3],
                // Both phases apply at rate 10. Ageing at rate 7 must
                // not change the analytic exponential time to acceptance.
                phases: vec![
                    super::super::phases::Phase {
                        answer: [10., 0., 0.],
                        advance: 7.,
                    },
                    super::super::phases::Phase {
                        answer: [10., 0., 0.],
                        advance: 0.,
                    },
                ],
                breakpoints: vec![1. / 7.],
            }),
            Err("unused".into()),
            Err("unused".into()),
        ],
        disposal: None,
        touch: None,
        report: None,
        fill_tilt: [0.; 2],
        level_law_atoms: None,
        resolutions: None,
        predictions: None,
        rates: &[],
        template_hits: &Default::default(),
        boundaries: None,
    };
    let mut state = super::marked_opening_tests::bid(ahead);
    state.core.economic_bbo_atoms = Some([100, 102]);
    state.core.official_mark_exact_atoms =
        Some(101 * 10i128.pow(crate::facts::MARK_EXACT_SCALE.into()));
    state.core.orders[0].as_mut().unwrap().remaining = 1;
    let mut ask = state.core.orders[0].unwrap();
    ask.key.id = 2;
    ask.price_ticks = 102;
    state.core.orders[1] = Some(ask);
    state.core.touch_lots = [Some(ahead + 3); 2];
    if pending {
        use super::super::joint_fill::{PendingCommand, RequestedOrder};
        for side in 0..2 {
            let o = state.core.orders[side].take().unwrap();
            state.core.pending[side] = Some(PendingCommand {
                id: side as u64 + 1,
                kind: CommandKind::Post,
                key: o.key,
                replacement: Some(RequestedOrder {
                    price_ticks: o.price_ticks,
                    lots: 1,
                }),
            });
        }
    }
    read(&contract, state, &law)
}
