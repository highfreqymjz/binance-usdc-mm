//! Service-level WAL tail policy and byte reserves, through `daemon::run`.
use exchange_connectors::daemon;
use mm_core::journal::{Journal, Tail, TailPolicy};
use std::{path::Path, time::Duration};

fn example(dir: &Path) -> daemon::ConfigFile {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut c: daemon::ConfigFile = serde_json::from_slice(
        &std::fs::read(root.join("tests/fixtures/binance-core-config.json")).unwrap(),
    )
    .unwrap();
    c.core_wal = dir.join("core.wal");
    c.evidence_wal = dir.join("raw.wal");
    c.stop_file = dir.join("stop");
    c
}

fn reload(c: &daemon::ConfigFile) -> daemon::ConfigFile {
    serde_json::from_slice(&serde_json::to_vec(c).unwrap()).unwrap()
}

#[test]
fn defaults_are_strict_with_proportional_reserves() {
    let t = tempfile::tempdir().unwrap();
    let mut c = example(t.path());
    assert_eq!(c.wal_tail_policy, TailPolicy::Strict);
    let maximum = c.maximum_core_wal_bytes;
    assert_eq!(c.core_wal_reserves(), (maximum / 8, maximum / 16));
    c.validate().unwrap();

    c.core_wal_reserved_bytes = Some(maximum / 4);
    assert!(c.validate().is_err(), "reserve larger than soft");
    c.core_wal_reserved_bytes = None;
    c.core_wal_soft_bytes = Some(maximum + 1);
    assert!(c.validate().is_err(), "soft beyond the limit");
    // The halt latches one maximum record early; that record must fit.
    c.core_wal_soft_bytes = Some(maximum - c.maximum_record_bytes as u64);
    assert!(c.validate().is_err(), "no room for one record");
    c.core_wal_soft_bytes = Some(0);
    c.core_wal_reserved_bytes = Some(0);
    c.validate().unwrap();
}

#[test]
fn service_repairs_torn_tail_only_when_configured_and_refuses_detached_cursor() {
    let t = tempfile::tempdir().unwrap();
    let c = example(t.path());
    daemon::run(reload(&c), false, Some(Duration::ZERO)).unwrap();
    let complete = std::fs::read(&c.core_wal).unwrap();
    let cut = complete.len() as u64 - 5;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&c.core_wal)
        .unwrap()
        .set_len(cut)
        .unwrap();
    let Tail::Torn { offset, bytes } =
        Journal::inspect_tail(&c.core_wal, c.maximum_record_bytes).unwrap()
    else {
        panic!("expected a torn core tail");
    };
    assert_eq!(offset + bytes, cut);

    // Default: refuse, leave the file and quarantine untouched.
    let refused = daemon::run(reload(&c), true, Some(Duration::ZERO))
        .err()
        .unwrap();
    assert!(refused.contains("torn tail"), "{refused}");
    assert_eq!(std::fs::metadata(&c.core_wal).unwrap().len(), cut);
    assert!(!t.path().join("quarantine").exists());

    // The truncated record was already referenced by learning evidence.
    // Quarantine the bytes, but do not resume from a detached cursor.
    let mut repair = reload(&c);
    repair.wal_tail_policy = TailPolicy::RepairTorn;
    let refused = daemon::run(repair, true, Some(Duration::ZERO))
        .err()
        .expect("a detached learning cursor must prevent resume");
    assert!(refused.contains("learning cursor does not belong to the canonical WAL chain"));
    let mut quarantine = std::fs::read_dir(t.path().join("quarantine")).unwrap();
    let tail = quarantine.next().unwrap().unwrap().path();
    assert!(quarantine.next().is_none());
    assert_eq!(
        std::fs::read(tail).unwrap(),
        &complete[offset as usize..cut as usize]
    );
    assert_eq!(
        Journal::inspect_tail(&c.core_wal, c.maximum_record_bytes).unwrap(),
        Tail::Clean
    );
}
