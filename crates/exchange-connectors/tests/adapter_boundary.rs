//! The registry exercises actual worker callbacks and pure durable encoding.
//! No account credentials and no exchange network access.
use exchange_connectors::{
    Environment, Venue,
    adapters::synthetic::{SyntheticAdapter, SyntheticConfig},
    execution::Binding,
    registry::{AdapterRegistry, default_registry},
    rest::{Client, Query},
    stream::{Options, Record},
};
use mm_core::{
    engine::{Config, State},
    joint::control::{Action, Command},
    joint::market::OrderKey,
};
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};
fn options() -> Options {
    Options {
        broker: None,
        gate: None,
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: "PF_XBTUSD".into(),
        timeout_ms: 10,
        maximum_bytes: 4096,
        duration: None,
        reconnects: 0,
        private: false,
        origin: Instant::now(),
        base_ns: 1,
        restart: Default::default(),
        overload: Default::default(),
        stop: Arc::new(AtomicBool::new(false)),
        tuning: Default::default(),
    }
}
fn record() -> Record {
    Record {
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: "PF_XBTUSD".into(),
        connection: 1,
        receive_ns: 1,
        kind: "public".into(),
        payload: serde_json::json!({"feed":"heartbeat"}),
        raw: Some("{}".into()),
    }
}
fn binding() -> (Binding, State) {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/kraken-service.json")).unwrap();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    (binding, State::new(config).unwrap())
}
#[test]
fn fixture_and_live_adapters_use_the_same_registry_worker_entry() {
    let mut registry = default_registry();
    registry.register(
        "synthetic".into(),
        Box::new(SyntheticAdapter::new(SyntheticConfig {
            records: vec![record()],
            failure: None,
        })),
    );
    let mut received = vec![];
    registry
        .run_stream("synthetic", options(), &mut |r| {
            received.push(r);
            Ok(())
        })
        .unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].receive_ns, 1);
    assert!(
        registry
            .run_stream("unknown", options(), &mut |_| panic!(
                "unknown key emitted a fact"
            ))
            .is_err()
    );
    let mut wrong = options();
    wrong.venue = Venue::Binance;
    assert!(
        registry
            .run_stream("kraken", wrong, &mut |_| panic!("foreign venue connected"))
            .is_err()
    );
}
#[test]
fn fixture_backpressure_fault_and_identity_are_not_silently_dropped() {
    let mut registry = AdapterRegistry::new();
    registry.register(
        "synthetic".into(),
        Box::new(SyntheticAdapter::new(SyntheticConfig {
            records: vec![record()],
            failure: Some("source exhausted".into()),
        })),
    );
    assert_eq!(
        registry
            .run_stream("synthetic", options(), &mut |_| Err("queue full".into()))
            .unwrap_err(),
        "queue full"
    );
    assert_eq!(
        registry
            .run_stream("synthetic", options(), &mut |_| Ok(()))
            .unwrap_err(),
        "source exhausted"
    );
    let mut wrong = options();
    wrong.environment = Environment::Live;
    assert!(
        registry
            .run_stream("synthetic", wrong, &mut |_| panic!("foreign facts"))
            .is_err()
    );
}
#[test]
fn production_adapter_uses_one_durable_encoder_and_bound_query_rules() {
    let registry = default_registry();
    let (mut binding, mut state) = binding();
    binding.contract.capabilities.post_only = true;
    state.config.contract = binding.contract.clone();
    let adapter = registry.get("kraken").unwrap();
    let command = Command {
        id: 1,
        after_ack: vec![],
        action: Action::Post {
            key: OrderKey {
                id: 1,
                generation: 0,
            },
            side: 1,
            price: 10,
            lots: 3,
        },
    };
    assert!(
        adapter
            .prepare(&(&binding).into(), &state, &command)
            .is_err(),
        "undurable command must have no wire request"
    );
    assert!(
        registry
            .get("binance")
            .unwrap()
            .capabilities(&(&binding).into())
            .is_err()
    );
    state.commands.insert(
        command.id,
        mm_core::engine::Intent {
            command: command.clone(),
            status: mm_core::engine::CommandStatus::Prepared,
            created_ns: 0,
            expires_ns: 10_000_000,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        },
    );
    let wire = adapter
        .prepare(&(&binding).into(), &state, &command)
        .unwrap();
    assert_eq!(wire.parameters["size"], "0.003");
    assert_eq!(wire.parameters["limitPrice"], "5.0");
    assert_eq!(wire.parameters["symbol"], "PF_XBTUSD");
    let mut changed = command.clone();
    changed.action = Action::Post {
        key: OrderKey {
            id: 1,
            generation: 0,
        },
        side: -1,
        price: 10,
        lots: 3,
    };
    assert!(
        adapter
            .prepare(&(&binding).into(), &state, &changed)
            .is_err()
    );
    let client = Client::new(
        Venue::Kraken,
        Environment::Demo,
        Duration::from_millis(10),
        4096,
    )
    .unwrap();
    let (wire, private) = adapter
        .query_request(&(&binding).into(), &client, Query::Book, None)
        .unwrap();
    assert_eq!(wire.path, "/derivatives/api/v3/orderbook");
    assert_eq!(wire.parameters["symbol"], "PF_XBTUSD");
    assert!(!private);
    let client = Client::new(
        Venue::Kraken,
        Environment::Live,
        Duration::from_millis(10),
        4096,
    )
    .unwrap();
    assert!(
        adapter
            .query_request(&(&binding).into(), &client, Query::Account, None)
            .is_err()
    );
}

#[test]
fn active_snapshot_retains_partial_fill_and_rejects_unknown_scope() {
    let (binding, _) = binding();
    let raw = serde_json::to_vec(&serde_json::json!({"result":"success", "openOrders":[{
        "order_id":"exchange-1", "cliOrdId":binding.client_id(1).unwrap(),
        "symbol":"PF_XBTUSD", "side":"buy", "limitPrice":"100.0",
        "unfilledSize":"1.250", "filledSize":"0.750"
    }]}))
    .unwrap();
    let orders = exchange_connectors::reconcile::open_orders(&binding, &raw).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].total, 2000);
    assert_eq!(orders[0].filled, 750);
    assert!(!orders[0].terminal);
    let mut root: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    root["openOrders"][0]["symbol"] = serde_json::json!("PF_ETHUSD");
    assert!(
        exchange_connectors::reconcile::open_orders(&binding, &serde_json::to_vec(&root).unwrap())
            .is_err()
    );
    assert!(
        exchange_connectors::reconcile::open_orders(&binding, br#"{"result":"success"}"#).is_err()
    );
}

#[test]
fn protocol_binding_reads_old_json_and_preserves_namespaces_without_venue_enum() {
    use exchange_connectors::adapter::ProtocolBinding;
    let (legacy, _) = binding();
    let generic: ProtocolBinding =
        serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
    assert_eq!(
        generic.client_id(42).unwrap(),
        legacy.client_id(42).unwrap()
    );
    assert_eq!(
        generic.order_id(&legacy.client_id(42).unwrap()).unwrap(),
        42
    );
    let mut third = generic;
    third.adapter_key = "third_protocol".into();
    third.contract.identity.venue = "third_protocol".into();
    third.validate().unwrap();
    assert!(
        third.builtin().is_err(),
        "custom protocol must not fall back to Kraken/Binance"
    );
    assert_ne!(third.client_id(42).unwrap(), legacy.client_id(42).unwrap());
}

#[test]
fn synthetic_adapter_rejects_all_venue_mutation_and_network() {
    use exchange_connectors::adapters::synthetic::{SyntheticAdapter, SyntheticConfig};
    use exchange_connectors::registry::AdapterRegistry;
    use exchange_connectors::rest::Query;
    use mm_core::joint::control::{Action, Command};
    use mm_core::joint::market::OrderKey;

    let mut registry = AdapterRegistry::new();
    registry.register(
        "synthetic".into(),
        Box::new(SyntheticAdapter::new(SyntheticConfig {
            records: vec![],
            failure: None,
        })),
    );
    let registry = &registry;
    let (mut binding, mut state) = binding();
    binding.contract.capabilities.post_only = true;
    state.config.contract = binding.contract.clone();
    let adapter = registry.get("synthetic").unwrap();

    // prepare (order write) must always be rejected by the fixture adapter.
    let command = Command {
        id: 1,
        after_ack: vec![],
        action: Action::Post {
            key: OrderKey {
                id: 1,
                generation: 0,
            },
            side: 1,
            price: 10,
            lots: 3,
        },
    };
    assert!(
        adapter
            .prepare(&(&binding).into(), &state, &command)
            .is_err(),
        "synthetic adapter must not prepare venue writes"
    );

    // query_request must always be rejected by the fixture adapter.
    let client = Client::new(
        Venue::Kraken,
        Environment::Demo,
        Duration::from_millis(10),
        4096,
    )
    .unwrap();
    assert!(
        adapter
            .query_request(&(&binding).into(), &client, Query::Book, None)
            .is_err(),
        "synthetic adapter must not prepare network queries"
    );

    // capabilities are all zero: no venue trading authority.
    let caps = adapter.capabilities(&(&binding).into()).unwrap();
    assert!(!caps.post_only);
    assert!(!caps.cancel);
    assert!(!caps.amend_loses_priority);
    assert!(!caps.reduce_only_limit);
    assert!(!caps.reduce_only_market);
}

#[test]
fn synthetic_adapter_fault_propagates_and_is_not_silently_dropped() {
    use exchange_connectors::adapters::synthetic::{SyntheticAdapter, SyntheticConfig};
    use exchange_connectors::registry::AdapterRegistry;
    use exchange_connectors::stream::{Options, Record};
    use std::sync::{Arc, atomic::AtomicBool};
    use std::time::Instant;

    let record = Record {
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: "PF_XBTUSD".into(),
        connection: 1,
        receive_ns: 1,
        kind: "public".into(),
        payload: serde_json::json!({"feed":"heartbeat"}),
        raw: Some("{}".into()),
    };

    let mut registry = AdapterRegistry::new();
    registry.register(
        "synthetic".into(),
        Box::new(SyntheticAdapter::new(SyntheticConfig {
            records: vec![record.clone()],
            failure: Some("simulated source fault".into()),
        })),
    );
    let options = Options {
        broker: None,
        gate: None,
        venue: Venue::Kraken,
        environment: Environment::Demo,
        symbol: "PF_XBTUSD".into(),
        timeout_ms: 10,
        maximum_bytes: 4096,
        duration: None,
        reconnects: 0,
        private: false,
        origin: Instant::now(),
        base_ns: 1,
        restart: Default::default(),
        overload: Default::default(),
        stop: Arc::new(AtomicBool::new(false)),
        tuning: Default::default(),
    };
    let err = registry
        .run_stream("synthetic", options, &mut |_| Ok(()))
        .unwrap_err();
    assert_eq!(err, "simulated source fault");
}
