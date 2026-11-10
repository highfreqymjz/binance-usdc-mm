//! Recovery must validate the whole chain under its writer lock with bounded
//! history memory, and must never repair a torn tail or accept a wrong header.
use mm_core::journal::Journal;
use serde_json::json;
use std::io::Write;

#[test]
fn streaming_resume_checks_header_chain_lock_and_append_position() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal");
    let mut writer = Journal::create(&path, 4096).unwrap();
    writer.append(&json!({"binding":"expected"})).unwrap();
    for n in 0..128 {
        writer.append(&n).unwrap();
    }
    assert!(Journal::resume_streaming(&path, 4096).is_err());
    drop(writer);
    assert!(
        Journal::resume_with(&path, 4096, |record| {
            if record.sequence == 1 && record.payload["binding"] != "wrong" {
                return Err("identity mismatch".into());
            }
            Ok(())
        })
        .is_err()
    );
    let mut count = 0;
    let mut writer = Journal::resume_with(&path, 4096, |record| {
        count += 1;
        assert_eq!(record.sequence, count);
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 129);
    assert_eq!(writer.append(&json!({"last":true})).unwrap(), 130);
    drop(writer);
    assert_eq!(Journal::reader(&path, 4096).unwrap().count(), 130);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(&[1]).unwrap();
    drop(file);
    let before = std::fs::read(&path).unwrap();
    assert!(Journal::resume_streaming(&path, 4096).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn total_byte_limit_is_checked_before_writing_and_includes_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bounded.wal");
    let mut writer = Journal::create(&path, 4096).unwrap();
    writer.append(&"first").unwrap();
    let length = std::fs::metadata(&path).unwrap().len();
    writer.set_maximum_bytes(length).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(writer.append(&"second").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(writer);
    let mut writer = Journal::resume_streaming(&path, 4096).unwrap();
    assert!(writer.set_maximum_bytes(length - 1).is_err());
    writer.set_maximum_bytes(length).unwrap();
    assert!(writer.append(&"second").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
