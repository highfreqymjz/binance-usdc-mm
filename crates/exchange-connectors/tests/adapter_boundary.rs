//! The registry exercises actual worker callbacks and pure durable encoding.
//! No account credentials and no exchange network access.
use exchange_connectors::{
    Environment, Venue,
    execution::Binding,
    registry::default_registry,
    rest::{Client, Query},
};
use mm_core::{
    engine::{Config, State},
    joint::control::{Action, Command},
    joint::market::OrderKey,
};
use std::time::Duration;
fn binding() -> (Binding, State) {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    (binding, State::new(config).unwrap())
}

#[test]
fn unsupported_venue_identity_is_rejected_before_configuration_side_effects() {
    // The public venue type is the first boundary: legacy venue identities
    // must fail deserialization before a daemon can construct a registry,
    // arm networking, or create either WAL.
    for venue in ["kraken", "coinbase", "third_protocol"] {
        let raw = format!(r#"{{"venue":"{venue}"}}"#);
        assert!(
            serde_json::from_str::<Venue>(&raw).is_err(),
            "unsupported venue `{venue}` was accepted"
        );
    }

    // Exercise the actual daemon config boundary with all side-effect paths
    // pointed at a fresh temporary directory. An unsupported venue cannot
    // reach `run_stoppable`, so none of its WALs or stop markers can appear.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut config: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("tests/fixtures/binance-core-config.json")).unwrap(),
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let paths = ["core.wal", "evidence.wal", "stop"];
    for (key, name) in [
        ("core_wal", paths[0]),
        ("evidence_wal", paths[1]),
        ("stop_file", paths[2]),
    ] {
        config[key] = serde_json::json!(temp.path().join(name));
    }
    config["binding"]["venue"] = serde_json::json!("kraken");
    assert!(serde_json::from_value::<exchange_connectors::daemon::ConfigFile>(config).is_err());
    for path in paths {
        assert!(
            !temp.path().join(path).exists(),
            "unexpected side effect: {path}"
        );
    }
}
#[test]
fn production_adapter_uses_one_durable_encoder_and_bound_query_rules() {
    let registry = default_registry();
    let (mut binding, mut state) = binding();
    binding.contract.capabilities.post_only = true;
    std::sync::Arc::make_mut(&mut state.config).contract = binding.contract.clone();
    let adapter = registry.get("binance").unwrap();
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
        adapter.prepare(&binding, &state, &command).is_err(),
        "undurable command must have no wire request"
    );
    let adapter_capabilities = registry
        .get("binance")
        .unwrap()
        .capabilities(&binding)
        .unwrap();
    assert!(adapter_capabilities.post_only);
    assert!(adapter_capabilities.cancel);
    assert!(adapter_capabilities.amend_loses_priority);
    assert!(adapter_capabilities.reduce_only_limit);
    assert!(adapter_capabilities.reduce_only_market);
    let mut wrong_identity = binding.clone();
    wrong_identity.contract.identity.venue = "unregistered".into();
    assert!(
        registry
            .get("binance")
            .unwrap()
            .capabilities(&wrong_identity)
            .is_err()
    );
    assert!(
        registry
            .get("binance")
            .unwrap()
            .prepare(&wrong_identity, &state, &command)
            .is_err()
    );
    state.commands.insert(
        command.id,
        mm_core::engine::Intent {
            decision_certificate: None,
            command: command.clone(),
            status: mm_core::engine::CommandStatus::Prepared,
            created_ns: 0,
            attempted_ns: None,
            expires_ns: 10_000_000,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        },
    );
    let wire = adapter.prepare(&binding, &state, &command).unwrap();
    assert_eq!(wire.parameters["quantity"], "0.003");
    assert_eq!(wire.parameters["price"], "5.0");
    assert_eq!(wire.parameters["symbol"], "BTCUSDC");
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
    assert!(adapter.prepare(&binding, &state, &changed).is_err());
    let client = Client::new(
        Venue::Binance,
        Environment::Demo,
        Duration::from_millis(10),
        4096,
    )
    .unwrap();
    assert!(
        registry
            .get("binance")
            .unwrap()
            .query_request(&wrong_identity, &client, Query::Book, None)
            .is_err()
    );
    let (wire, private) = adapter
        .query_request(&binding, &client, Query::Book, None)
        .unwrap();
    assert_eq!(wire.path, "/fapi/v1/depth");
    assert_eq!(wire.parameters["symbol"], "BTCUSDC");
    assert!(!private);
    let client = Client::new(
        Venue::Binance,
        Environment::Live,
        Duration::from_millis(10),
        4096,
    )
    .unwrap();
    assert!(
        adapter
            .query_request(&binding, &client, Query::Account, None)
            .is_err()
    );
}

#[test]
fn active_snapshot_retains_partial_fill_and_rejects_unknown_scope() {
    let (binding, _) = binding();
    let raw = serde_json::to_vec(&serde_json::json!([{
        "orderId": 1, "clientOrderId": binding.client_id(1).unwrap(),
        "symbol":"BTCUSDC", "side":"BUY", "price":"100.0",
        "origQty":"2.000", "executedQty":"0.750", "positionSide":"BOTH",
        "status":"NEW"
    }]))
    .unwrap();
    let orders = exchange_connectors::reconcile::open_orders(&binding, &raw).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].total, 2000);
    assert_eq!(orders[0].filled, 750);
    assert!(!orders[0].terminal);
    let mut root: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    root[0]["symbol"] = serde_json::json!("ETHUSDC");
    assert!(
        exchange_connectors::reconcile::open_orders(&binding, &serde_json::to_vec(&root).unwrap())
            .is_err()
    );
    assert!(
        exchange_connectors::reconcile::open_orders(&binding, br#"{"unexpected":true}"#).is_err()
    );
}
