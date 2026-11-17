//! Engine resume and watchdog fork over a core WAL with a torn final record.
use mm_core::{
    engine::{Config, Engine, Event},
    journal::{Journal, Tail, TailPolicy},
};
use std::path::Path;

const MAX: usize = 1_000_000;

fn config() -> Config {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}

fn mark(receive_ns: u64) -> Event {
    Event::OfficialMark(mm_core::facts::OfficialMark {
        price_atoms: 500 + receive_ns as i64,
        receive_ns,
    })
}

/// A core WAL with three marks, cut inside the third. Returns the length of
/// the complete prefix.
fn torn_core_wal(path: &Path) -> u64 {
    let mut engine = Engine::create(path, config(), MAX).unwrap();
    engine.apply(mark(1)).unwrap();
    engine.apply(mark(2)).unwrap();
    let prefix = std::fs::metadata(path).unwrap().len();
    engine.apply(mark(3)).unwrap();
    drop(engine);
    let full = std::fs::metadata(path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len((prefix + full) / 2)
        .unwrap();
    prefix
}

#[test]
fn strict_resume_refuses_and_repair_resumes_the_complete_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("core.wal");
    let prefix = torn_core_wal(&path);
    let torn = std::fs::read(&path).unwrap();
    assert!(matches!(
        Journal::inspect_tail(&path, MAX).unwrap(),
        Tail::Torn { offset, .. } if offset == prefix
    ));

    let refused = Engine::resume(&path, MAX).err().unwrap();
    assert!(refused.contains("torn tail"), "{refused}");
    assert_eq!(std::fs::read(&path).unwrap(), torn);

    let (engine, report) = Engine::resume_with_policy(&path, MAX, TailPolicy::RepairTorn).unwrap();
    let report = report.unwrap();
    assert_eq!(report.offset, prefix);
    assert_eq!(report.bytes, torn.len() as u64 - prefix);
    assert_eq!(
        std::fs::read(report.quarantine.as_ref().unwrap()).unwrap(),
        &torn[prefix as usize..]
    );
    // Only the acknowledged marks are replayed; the torn third never happened.
    assert_eq!(engine.state().official_mark.as_ref().unwrap().receive_ns, 2);
    drop(engine);
    assert_eq!(Journal::inspect_tail(&path, MAX).unwrap(), Tail::Clean);
    // Initialize, two marks, Restart.
    assert_eq!(Journal::read(&path, MAX).unwrap().len(), 4);
}

#[test]
fn watchdog_fork_leaves_out_a_torn_source_tail_without_touching_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("core.wal");
    let prefix = torn_core_wal(&source);
    let torn = std::fs::read(&source).unwrap();

    assert!(
        Engine::fork_recovery(&source, &dir.path().join("strict.wal"), MAX, 100, || Ok(()))
            .is_err()
    );
    let (fork, report) = Engine::fork_recovery_with_policy(
        &source,
        &dir.path().join("emergency.wal"),
        MAX,
        100,
        TailPolicy::RepairTorn,
        || Ok(()),
    )
    .unwrap();
    let report = report.unwrap();
    assert_eq!(report.offset, prefix);
    assert!(report.quarantine.is_none());
    assert_eq!(fork.state().official_mark.as_ref().unwrap().receive_ns, 2);
    assert!(fork.state().halted.contains("watchdog_takeover"));
    assert_eq!(std::fs::read(&source).unwrap(), torn);
    assert!(!dir.path().join("quarantine").exists());
}
