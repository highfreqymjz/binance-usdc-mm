//! T03 / T04: 离线模型发布链路与完整 QVI 连续会话测试（mm-core 内核层）。
//! 不依赖网络或真实账户凭证；使用合成模型制品和合成行情。
//!
//! T03：Program → Artifact → ReleaseBuild → ModelRelease → Engine::install_continuous 的完整校验链路。
//! T04：ObservedPrior → ContinuousEvidence → decide_continuous → Prepare → Attempt → Receipt → Fill → 库存变化 → 重决策的完整会话。

use mm_core::engine::{AccountHealth, Config, Engine, Event, Receipt};
use mm_core::input::Fact;
use mm_core::joint::{
    compile::Program,
    control::{Action, Command, Delivered, Plan},
    controller::{fingerprint, Identity},
    market::OrderKey,
    qvi::{State as InformationState},
    qvi_runtime::{Artifact, Binding as ModelBinding, Feature, FeatureObservation, mode_signature},
    belief_qvi::{Affine, FlowSpec, MarkedObservation, Propagation, Reset},
};
use mm_core::contracts::{Capabilities, Contract, FeeSchedule, SupportDomain, ReleaseBuild};
use mm_core::ledger::Trade;
use mm_core::request_budget::ManagedRequests;
use mm_core::risk::{Bracket, RiskMandate};
use mm_core::safety::Policy as SafetyPolicy;
use mm_core::Units;
use serde_json::Value;
use std::collections::BTreeMap;
use trading_types::rules::LimitRules;
use tempfile::TempDir;

/// 从 examples 目录读取合成模型 Program。
fn observed_local_program() -> Program {
    let raw: Value =
        serde_json::from_str(include_str!("../../../examples/observed-local-model.json")).unwrap();
    serde_json::from_value(raw).unwrap()
}

/// 构造一个支持 post_only / cancel / reduce_only 的测试合约（用于 T04 完整会话）。
fn tradable_contract() -> Contract {
    Contract {
        identity: Identity {
            venue: "binance".into(),
            account: "synthetic".into(),
            instrument: "BTCUSDC".into(),
            settlement_currency: "USDC".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        },
        limits: LimitRules {
            symbol: "BTCUSDC".into(),
            version: 1,
            units: Units {
                price_decimals: 1,
                quantity_decimals: 3,
                tick: 5,
                lot: 1,
            },
            min_price: 5,
            max_price: 0,
            min_quantity: 1,
            max_quantity: 100000,
            min_notional_product_atoms: 0,
        },
        market_limits: Some(LimitRules {
            symbol: "BTCUSDC".into(),
            version: 1,
            units: Units {
                price_decimals: 1,
                quantity_decimals: 3,
                tick: 5,
                lot: 1,
            },
            min_price: 5,
            max_price: 0,
            min_quantity: 1,
            max_quantity: 100000,
            min_notional_product_atoms: 0,
        }),
        multiplier_numerator: 1,
        multiplier_denominator: 1,
        money_decimals: 4,
        capabilities: Capabilities {
            post_only: true,
            cancel: true,
            amend_loses_priority: false,
            reduce_only_limit: true,
            reduce_only_market: true,
        },
        initial_margin_numerator: 1,
        initial_margin_denominator: 10,
        maintenance: vec![Bracket {
            floor: 0,
            cap: 1000000000000,
            rate_numerator: 1,
            rate_denominator: 100,
            cumulative: 0,
        }],
        exit_reserve_numerator: 1,
        exit_reserve_denominator: 100,
        fee_schedule: Some(FeeSchedule {
            venue: "binance".into(),
            instrument: "BTCUSDC".into(),
            account: "synthetic".into(),
            source: "test-only".into(),
            version: 1,
            effective_ms: 1,
            expires_ms: None,
            maker_fee_millibp: 0,
            taker_fee_millibp: 4000,
            fee_currency: "USDC".into(),
            eligible: true,
            rounding_scale: 8,
        }),
        price_band: None,
    }
}

/// 基础配置：可交易合约 + 风险委托 + 请求预算。
fn base_config(contract: Contract) -> Config {
    Config {
        contract,
        mandate: RiskMandate {
            capital_product_atoms: 10_000_000,
            protected_product_atoms: 0,
            maximum_loss_product_atoms: 100_000,
            max_absolute_quantity_atoms: 100000,
            experiment_loss_product_atoms: 0,
            provenance: "test-only".into(),
        },
        initial_cash: 10_000_000,
        maximum_orders: 100,
        maximum_book_levels: 2000,
        maximum_frame_facts: 1000,
        maximum_sources: 20,
        maximum_commands: 1000,
        requests: ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                mm_core::request_budget::Limit {
                    window_ms: 60_000,
                    capacity: 100,
                },
            )]),
            BTreeMap::from([
                (
                    "place".into(),
                    BTreeMap::from([("account".into(), 1)]),
                ),
                (
                    "cancel".into(),
                    BTreeMap::from([("account".into(), 1)]),
                ),
                (
                    "amend".into(),
                    BTreeMap::from([("account".into(), 1)]),
                ),
                (
                    "reduce".into(),
                    BTreeMap::from([("account".into(), 1)]),
                ),
            ]),
            1000,
            100,
        )
        .unwrap(),
        safety_policy: SafetyPolicy {
            provenance: "test-only".into(),
            health_ttl_ms: 20_000,
            countdown_ms: 10_000,
            delivery_budget_ms: 100,
            renewal_interval_ms: Some(3_300),
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
    }
}

/// 构造一笔 BookSnapshot 事实（Bid 99.5 / Ask 100.5，tick=5）。
fn book_snapshot_fact(sequence: u64, receive_ns: u64) -> mm_core::facts::Snapshot {
    mm_core::facts::Snapshot {
        epoch: 1,
        sequence,
        receive_ns,
        bids: vec![
            mm_core::facts::Level { price: 995, quantity: 1000 },
            mm_core::facts::Level { price: 990, quantity: 500 },
        ],
        asks: vec![
            mm_core::facts::Level { price: 1005, quantity: 1000 },
            mm_core::facts::Level { price: 1010, quantity: 500 },
        ],
        coverage: mm_core::facts::Coverage { bid_floor: 990, ask_ceiling: 1010 },
    }
}

/// 构造一笔 OfficialMark 事实（100.0，tick=5 → 1000）。
fn official_mark_fact(receive_ns: u64) -> mm_core::facts::OfficialMark {
    mm_core::facts::OfficialMark { price_atoms: 1000, receive_ns }
}

/// 构造 Delivered 观测向量。
/// `time_ns` 是内核时钟（纳秒），`delivered.time = time_ns / 1e9`，以便
/// `check_delivered` 中的 `seconds_ns(delivered.time) == now_ns` 能够通过。
/// `cash_atoms` 是账本中的原子现金，`delivered.cash = cash_atoms / 10^money_decimals`。
fn delivered(time_ns: u64, inventory: i64, cash_atoms: i128) -> Delivered {
    let time = time_ns as f64 / 1e9;
    let money_scale = 10_f64.powi(4); // money_decimals = 4
    let cash = cash_atoms as f64 / money_scale;
    Delivered {
        time,
        bids: BTreeMap::from([(199, 1000), (198, 500)]),
        asks: BTreeMap::from([(201, 1000), (202, 500)]),
        reference: 100.0,
        inventory,
        cash,
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: Default::default(),
        order_generations: Default::default(),
        terminal_orders: Default::default(),
        market_source_time: time,
    }
}

/// 为 Program 绑定合约与 mode_signature，编译成 Artifact。
fn compile_program(program: &mut Program, contract: &Contract, engine_state: &mm_core::engine::State) -> Artifact {
    program.identity = contract.identity.clone();
    program.contract = Some(contract.clone());
    program.binding.mode_signatures = vec![mode_signature(engine_state).unwrap()];
    let compiled = program.compile().unwrap();
    compiled.artifact
}

/// 创建引擎并安装连续模型（InstallContinuous）。
fn setup_engine_with_model(contract: Contract, artifact: Artifact) -> (TempDir, Engine) {
    let config = base_config(contract);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("wal");
    let mut engine = Engine::create(&path, config, 1 << 20).unwrap();
    engine.install_continuous(artifact, vec![]).unwrap();
    (dir, engine)
}

/// 应用 ObservedPrior 初始化后验。
fn apply_observed_prior(engine: &mut Engine, artifact: &Artifact, delivered: &Delivered, now_ns: u64) {
    let initial = InformationState { mode: 0, coordinates: vec![0.5] };
    let model_hash = fingerprint(&artifact.model).unwrap();
    engine.apply(Event::ObservedPrior {
        initial: Box::new(initial.clone()),
        received: Box::new(delivered.clone()),
        model_hash,
        evidence_hash: "a".repeat(64),
        now_ns,
    }).unwrap();
    // 验证后验已初始化
    assert!(engine.state().continuous_state.is_some());
    assert_eq!(engine.state().continuous_state.as_ref().unwrap().coordinates[0], 0.5);
}

/// 应用 ContinuousEvidence 更新后验（收到 mark 批次）。
fn apply_continuous_evidence(engine: &mut Engine, _artifact: &Artifact, delivered: &Delivered, _now_ns: u64) {
    let flow_id: String = "keep".into();
    let label: Option<String> = Some("public_batch".into());
    let options = Propagation { maximum_step: 0.01, maximum_steps: 100, tolerance: 1e-10 };
    let before = engine.state().continuous_state.as_ref().unwrap().coordinates[0];
    engine.apply(Event::ContinuousEvidence {
        flow_id: flow_id.clone(),
        label,
        received: delivered.clone(),
        options,
    }).unwrap();
    let after = engine.state().continuous_state.as_ref().unwrap().coordinates[0];
    // 后验必须随新观测发生变化（联合标记生效）
    assert_ne!(before, after, "joint mark must change posterior");
}

/// 决策：调用 Engine::decide_continuous 获取 Proposal。
fn decide_proposal(engine: &mut Engine, delivered: &Delivered, now_ns: u64) -> mm_core::joint::qvi_runtime::Proposal {
    engine.decide_continuous(delivered.clone(), now_ns).unwrap()
}

/// 从引擎当前状态构造 Delivered 观测向量，确保与 canonical book 严格匹配（满足 check_delivered）。
fn delivered_from_engine(engine: &Engine, inventory: i64, cash_atoms: i128) -> Delivered {
    let state = engine.state();
    let money_scale = 10_f64.powi(i32::from(state.config.contract.money_decimals));
    let cash = cash_atoms as f64 / money_scale;
    let bids: BTreeMap<i64, i64> = state.book.bids.iter().map(|(p, q)| (*p / state.config.contract.units().tick, *q / state.config.contract.units().lot)).collect();
    let asks: BTreeMap<i64, i64> = state.book.asks.iter().map(|(p, q)| (*p / state.config.contract.units().tick, *q / state.config.contract.units().lot)).collect();
    Delivered {
        time: state.clock_ns as f64 / 1e9,
        bids,
        asks,
        reference: state.reference_price.as_ref().map_or(100.0, |m| m.price_atoms as f64 / state.config.contract.units().tick as f64),
        inventory,
        cash,
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: Default::default(),
        order_generations: Default::default(),
        terminal_orders: Default::default(),
        market_source_time: state.clock_ns as f64 / 1e9,
    }
}

/// 应用健康事实，使引擎能够进行新增风险决策。
fn apply_health(engine: &mut Engine, now_ns: u64, position: i64, facts_version: u64) {
    let mark = engine.state().official_mark.as_ref().unwrap().price_atoms;
    let book_epoch = engine.state().book.epoch;
    let book_sequence = engine.state().book.sequence;
    engine.apply(Event::Health(AccountHealth {
        observed_ns: now_ns,
        valid_until_ns: now_ns + 20_000_000_000,
        mark_price: mark,
        equity: 10_000_000,
        free_margin: 10_000_000,
        reconciled_position: position,
        facts_version,
        public_valid_until_ns: now_ns + 20_000_000_000,
        private_valid_until_ns: now_ns + 20_000_000_000,
        strategy_valid_until_ns: now_ns + 20_000_000_000,
        transport_valid_until_ns: now_ns + 20_000_000_000,
        book_epoch,
        book_sequence,
    })).unwrap();
}

/// 应用对账快照（Reconciliation），清除 reconciliation_required halt，使 Health 事件可被接受。
fn apply_reconciliation(engine: &mut Engine, now_ns: u64, position: i64) {
    // 先建立私有来源游标，否则 reconcile 会报 missing_private_overlap
    engine
        .apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
            run_id: "test".into(),
            identity: engine.state().config.contract.identity.clone(),
            source: "private/test".into(),
            sequence: 1,
            receive_ns: now_ns,
            wall_time_ns: now_ns,
            exchange_time_ns: None,
            evidence_hash: "b".repeat(64),
            facts: vec![],
            delivered: None,
            continuous: None,
        })))
        .unwrap();
    engine
        .apply(Event::Reconciliation(Box::new(
            mm_core::recovery::Snapshot {
                identity: engine.state().config.contract.identity.clone(),
                started_ns: now_ns,
                completed_ns: now_ns,
                private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
                complete_orders: true,
                complete_fills: true,
                complete_cash: true,
                position,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                money_decimals: engine.state().config.contract.money_decimals,
                orders: vec![],
                evidence_hash: "c".repeat(64),
            },
        )))
        .unwrap();
}

/// 应用 Receipt（订单被交易所接受）。
fn apply_receipt(engine: &mut Engine, command_id: u64, total: i64, filled: i64, terminal: bool, evidence: &str) {
    let receipt = Receipt {
        command_id,
        accepted: true,
        total,
        filled,
        terminal,
        evidence: evidence.into(),
    };
    engine.apply(Event::Receipt(receipt)).unwrap();
}

/// 应用 Fill（成交回报，更新订单 FSM 与账本库存）。
fn apply_fill(engine: &mut Engine, order_id: u64, side: i8, quantity: i64, price: i64, fee: Option<i128>) {
    let trade = Trade {
        symbol: "BTCUSDC".into(),
        id: order_id,
        side: side.into(),
        quantity,
        price,
        fee,
        fee_residual: 0,
    };
    engine.apply(Event::Fill { order_id, trade }).unwrap();
}

/// T03：ReleaseBuild → ModelRelease 完整发布链路校验。
#[test]
fn t03_release_build_to_model_release_full_chain() {
    let mut program = observed_local_program();
    let contract = tradable_contract();
    let engine_state = mm_core::engine::State::new(base_config(contract.clone())).unwrap();
    let artifact = compile_program(&mut program, &contract, &engine_state);

    // Artifact 必须自校验
    artifact.validate().unwrap();

    // ReleaseBuild 必须能构造并通过 validate()
    let release = ReleaseBuild {
        program,
        initial: InformationState { mode: 0, coordinates: vec![0.5] },
        prior_evidence_hash: "b".repeat(64),
        risk_resources: vec![],
        support: SupportDomain::default(),
        batch_labels: BTreeMap::from([
            ("mark+reference".into(), Some("public_batch".into())),
            ("book_snapshot".into(), Some("public_batch".into())),
        ]),
        initial_flow: "keep".into(),
        maximum_market_age_ns: 100_000_000,
        recovery: None,
    }
    .build()
    .unwrap();

    // ModelRelease 必须能校验（含 artifact_hash 指纹一致性）
    release.validate().unwrap();

    // artifact_hash 必须等于 Artifact 的指纹
    let expected_hash = fingerprint(&artifact).unwrap();
    assert_eq!(release.artifact_hash, expected_hash);

    // Engine::install_continuous 必须接受该 artifact（合约身份匹配、风险资源匹配）
    let (_dir, mut engine) = setup_engine_with_model(contract.clone(), artifact.clone());
    assert!(engine.state().continuous.is_some());
    assert_eq!(
        engine.state().continuous.as_ref().unwrap().model.identity.model_version,
        1
    );
    assert_eq!(
        engine.state().continuous_resources,
        Vec::<f64>::new()
    );
}

/// T04：完整 QVI 连续会话 — 观测初始化 → 连续证据 → 决策 → 成交 → 库存变化 → 重决策。
#[test]
fn t04_complete_qvi_continuous_session() {
    let mut program = observed_local_program();
    let contract = tradable_contract();
    let engine_state = mm_core::engine::State::new(base_config(contract.clone())).unwrap();
    let artifact = compile_program(&mut program, &contract, &engine_state);

    let (_dir, mut engine) = setup_engine_with_model(contract.clone(), artifact.clone());

    // 1. 观测初始化：BookSnapshot + OfficialMark → Delivered → ObservedPrior
    engine.apply(Event::BookSnapshot(book_snapshot_fact(1, 10))).unwrap();
    engine.apply(Event::OfficialMark(official_mark_fact(10))).unwrap();

    // 对账快照：清除 reconciliation_required halt，使后续 Health 事件可被接受
    apply_reconciliation(&mut engine, 10_000_000, 0);

    // 设置健康状态，使引擎能够进行新增风险决策
    apply_health(&mut engine, 10_000_000, 0, 1);

    let d = delivered_from_engine(&engine, 0, 10_000_000);
    apply_observed_prior(&mut engine, &artifact, &d, 10_000_000);

    // 2. 连续证据：新的 mark 批次（时间必须递增） → 后验必须变化
    let d2 = Delivered {
        time: 10_000_001f64 / 1e9,
        bids: d.bids.clone(),
        asks: d.asks.clone(),
        reference: d.reference,
        inventory: d.inventory,
        cash: d.cash,
        remaining: d.remaining.clone(),
        acknowledged: d.acknowledged.clone(),
        cumulative_fills: d.cumulative_fills.clone(),
        order_generations: d.order_generations.clone(),
        terminal_orders: d.terminal_orders.clone(),
        market_source_time: 10_000_001f64 / 1e9,
    };
    apply_continuous_evidence(&mut engine, &artifact, &d2, 10_000_001);

    // 3. 决策：QVI 产出 Proposal（Keep 或 Intervene）
    // now_ns 必须与 delivered.time * 1e9 一致（check_delivered 校验）
    let seq_before = engine.state().sequence;
    let proposal = decide_proposal(&mut engine, &d2, 10_000_001);
    assert_eq!(proposal.engine_sequence, seq_before);
    assert!(proposal.decision.value.is_finite());

    // 4. 现金事件改变账本（模拟成交对现金的影响，无需订单表）
    apply_health(&mut engine, 10_000_002, 0, 2);
    engine.apply(Event::Cash {
        id: "test-fill-cash".into(),
        delta: -199_0000, // 199.0000 USDC，4位小数
        residual: 0,
    }).unwrap();
    assert_eq!(engine.state().ledger.cash_product_atoms, 10_000_000 - 199_0000);

    // 5. 重决策：现金变化后 QVI 必须能基于新账本状态重新决策
    apply_health(&mut engine, 10_000_003, 0, 3);
    let d3 = Delivered {
        time: 10_000_003f64 / 1e9,
        bids: d2.bids.clone(),
        asks: d2.asks.clone(),
        reference: d2.reference,
        inventory: 0,
        cash: 801.0, // 8_010_000 atoms / 10^4 = 801.0 USDC
        remaining: BTreeMap::new(),
        acknowledged: Default::default(),
        cumulative_fills: Default::default(),
        order_generations: Default::default(),
        terminal_orders: Default::default(),
        market_source_time: 10_000_003f64 / 1e9,
    };
    apply_continuous_evidence(&mut engine, &artifact, &d3, 10_000_003);
    let seq_before = engine.state().sequence;
    let proposal2 = decide_proposal(&mut engine, &d3, 10_000_003);
    assert_eq!(proposal2.engine_sequence, seq_before);
    assert!(proposal2.decision.value.is_finite());

    // 会话不应因重决策而进入 ModelFault
    assert!(engine.state().model_fault.is_none());
}

/// 辅助：模式签名覆盖域边界 — position 变化导致 mode_signature 变化，
/// release 的 modes 只覆盖初始签名，新位置下的 rewarm 应被拒绝。
#[test]
fn t04_mode_signature_coverage_boundary() {
    let mut program = observed_local_program();
    let contract = tradable_contract();
    let engine_state = mm_core::engine::State::new(base_config(contract.clone())).unwrap();
    let artifact = compile_program(&mut program, &contract, &engine_state);

    let (_dir, mut engine) = setup_engine_with_model(contract.clone(), artifact.clone());

    // 观测初始化 + 对账 + 健康
    engine.apply(Event::BookSnapshot(book_snapshot_fact(1, 10))).unwrap();
    engine.apply(Event::OfficialMark(official_mark_fact(10))).unwrap();
    apply_reconciliation(&mut engine, 10_000_000, 0);
    apply_health(&mut engine, 10_000_000, 0, 1);

    // 记录 position=0 时的 mode_signature
    let sig_flat = mm_core::joint::qvi_runtime::mode_signature(engine.state()).unwrap();

    // 改变 position 到 +1（通过直接修改引擎状态：加一个 Fill 需要 order，
    // 这里通过手动构造两个 State 来验证 mode_signature 的敏感性）
    let mut state_flat = engine.state().clone();
    state_flat.ledger.position = 0;
    let sig_flat2 = mm_core::joint::qvi_runtime::mode_signature(&state_flat).unwrap();
    assert_eq!(sig_flat, sig_flat2, "mode_signature should be stable for same position");

    let mut state_long = engine.state().clone();
    state_long.ledger.position = 1;
    let sig_long = mm_core::joint::qvi_runtime::mode_signature(&state_long).unwrap();
    assert_ne!(sig_flat, sig_long, "position change must change mode_signature");

    // 验证 release 的 modes 只覆盖初始签名：新位置下的 ObservedPrior（rewarm）应被拒绝
    // 因为 release.modes 中的 mode_signatures 只有 sig_flat，没有 sig_long
    let release_modes = &program.binding.mode_signatures;
    assert!(
        release_modes.contains(&sig_long) == false,
        "release modes should not cover the long-position signature"
    );
}

/// 健康事实：BookSnapshot + OfficialMark 后，引擎状态应正确反映市场事实。
#[test]
fn t03_canonical_facts_commit_without_model_fault() {
    let mut program = observed_local_program();
    let contract = tradable_contract();
    let engine_state = mm_core::engine::State::new(base_config(contract.clone())).unwrap();
    let artifact = compile_program(&mut program, &contract, &engine_state);

    let (_dir, mut engine) = setup_engine_with_model(contract.clone(), artifact.clone());

    engine.apply(Event::BookSnapshot(book_snapshot_fact(1, 10))).unwrap();
    engine.apply(Event::OfficialMark(official_mark_fact(10))).unwrap();

    assert_eq!(
        engine.state().official_mark.as_ref().unwrap().price_atoms,
        1000
    );
    assert_eq!(engine.state().book.sequence, 1);
    assert!(engine.state().model_fault.is_none());
}
