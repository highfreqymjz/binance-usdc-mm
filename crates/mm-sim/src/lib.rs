//! Offline recorded-data diagnostics, model-build tools, and numerical oracles.
//!
//! Recorded observations are processed through the production Session and
//! Engine. The remaining arithmetic modules are deterministic numerical
//! oracles; they do not generate markets, model own fills, authenticate, or
//! send orders. Real execution and economic acceptance require separate
//! evidence.

pub mod accounting;
pub mod book;
pub mod local_compute;
pub mod oracle;
pub mod recording_adapter;
pub mod release_calibration;
pub mod stats;
pub mod training_export;

/// Run recorded Binance public data through the production no-send Decision
/// Shadow service and its ordinary Session/Core event path.
pub fn run_recorded_decision_shadow(
    config: exchange_connectors::daemon::ConfigFile,
    public_recording: impl Into<std::path::PathBuf>,
    market_recording: impl Into<std::path::PathBuf>,
    resume: bool,
    duration: Option<std::time::Duration>,
) -> exchange_connectors::Result<exchange_connectors::daemon::Report> {
    let mut registry = exchange_connectors::AdapterRegistry::new();
    registry.register_input(
        "binance".into(),
        Box::new(recording_adapter::RecordingInputAdapter::new(
            public_recording,
            market_recording,
        )),
    );
    registry.register_output(
        "binance".into(),
        Box::new(recording_adapter::LocalComputeShadowOutput),
    );
    exchange_connectors::daemon::run_shadow_with_adapters(
        config,
        resume,
        duration,
        std::sync::Arc::new(registry),
    )
}

/// Run recorded public Binance input through the shared Core with the local
/// command calculator selected as the output target. This checks command
/// encoding, local acceptance/rejection, and Core order lifecycle wiring only;
/// it does not calculate fills, strategy returns, or real-order capability.
pub fn run_recorded_local_execution(
    config: exchange_connectors::daemon::ConfigFile,
    public_recording: impl Into<std::path::PathBuf>,
    market_recording: impl Into<std::path::PathBuf>,
    resume: bool,
    duration: Option<std::time::Duration>,
) -> exchange_connectors::Result<exchange_connectors::daemon::Report> {
    let mut registry = exchange_connectors::AdapterRegistry::new();
    registry.register_input(
        "binance".into(),
        Box::new(recording_adapter::RecordingInputAdapter::new(
            public_recording,
            market_recording,
        )),
    );
    registry.register_output(
        "binance".into(),
        Box::new(recording_adapter::LocalExecutionAdapter),
    );
    exchange_connectors::daemon::run_local_with_adapters(
        config,
        resume,
        duration,
        std::sync::Arc::new(registry),
    )
}
