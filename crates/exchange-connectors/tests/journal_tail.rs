//! Torn-tail classification and repair, and the byte-budget reserve.
//! Strict (the default) must keep refusing; RepairTorn may only drop one
//! incomplete final frame after quarantining it.
use mm_core::journal::{Class, Journal, Tail, TailPolicy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MAX: usize = 4096;
/// V2 segment 0 header: magic, first sequence, previous hash.
const HEAD: usize = 48;

fn payloads() -> Vec<Value> {
    vec![
        json!({"binding":"expected"}),
        json!({"text":"quote \" slash \\ newline \n tab \t 做市 ✓ \u{1F600}"}),
        json!([1, -2, 3.5, 1e-7, 18446744073709551615u64, null, true, false]),
        json!({"nested":{"a":[{"b":{"c":[[], {}, ""]}}]}, "empty":""}),
        json!("bare string"),
        json!(42),
        json!({"Attempt":{"command_id":7,"now_ns":123456789,"accounting_time":{"lower":1,"upper":2}}}),
    ]
}

/// A multi-frame journal plus the file length after each complete frame.
fn fixture(dir: &Path) -> (PathBuf, Vec<u8>, Vec<usize>) {
    let path = dir.join("source.wal");
    let mut writer = Journal::create(&path, MAX).unwrap();
    let mut ends = vec![HEAD];
    for payload in payloads() {
        writer.append(&payload).unwrap();
        ends.push(std::fs::metadata(&path).unwrap().len() as usize);
    }
    drop(writer);
    (path.clone(), std::fs::read(&path).unwrap(), ends)
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn quarantined(dir: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(dir.join("quarantine")) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn every_truncation_offset_recovers_exactly_the_complete_prefix() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, ends) = fixture(source.path());
    let expected = payloads();
    for cut in HEAD..=bytes.len() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.wal");
        std::fs::write(&path, &bytes[..cut]).unwrap();
        let complete = ends.iter().filter(|end| **end <= cut).count() - 1;
        let boundary = ends[complete];
        let torn = cut - boundary;

        // Read-only classification.
        let tail = Journal::inspect_tail(&path, MAX).unwrap();
        if torn == 0 {
            assert_eq!(tail, Tail::Clean, "cut={cut}");
        } else {
            assert_eq!(
                tail,
                Tail::Torn {
                    offset: boundary as u64,
                    bytes: torn as u64
                },
                "cut={cut}"
            );
        }

        // Strict is unchanged: a torn tail refuses and nothing is modified.
        let strict = Journal::resume_streaming(&path, MAX);
        assert_eq!(strict.is_err(), torn != 0, "cut={cut}");
        drop(strict);
        assert_eq!(Journal::read(&path, MAX).is_err(), torn != 0, "cut={cut}");
        assert_eq!(std::fs::read(&path).unwrap(), &bytes[..cut], "cut={cut}");
        assert!(quarantined(dir.path()).is_empty(), "cut={cut}");

        // A tolerant reader yields the prefix and never touches the source.
        let mut reader = Journal::reader_with_policy(&path, MAX, TailPolicy::RepairTorn).unwrap();
        let rows: Vec<_> = reader.by_ref().map(|row| row.unwrap().payload).collect();
        assert_eq!(rows, expected[..complete], "cut={cut}");
        assert_eq!(reader.torn().is_some(), torn != 0, "cut={cut}");
        assert_eq!(std::fs::read(&path).unwrap(), &bytes[..cut], "cut={cut}");

        // RepairTorn restores exactly the complete prefix.
        let mut seen = Vec::new();
        let (mut writer, report) =
            Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |record| {
                seen.push(record.payload.clone());
                Ok(())
            })
            .unwrap_or_else(|e| panic!("cut={cut}: {e}"));
        assert_eq!(seen, expected[..complete], "cut={cut}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            &bytes[..boundary],
            "cut={cut}"
        );
        if torn == 0 {
            assert!(report.is_none(), "cut={cut}");
            assert!(quarantined(dir.path()).is_empty(), "cut={cut}");
        } else {
            let report = report.unwrap();
            let dropped = &bytes[boundary..cut];
            assert_eq!(report.offset, boundary as u64, "cut={cut}");
            assert_eq!(report.bytes, torn as u64, "cut={cut}");
            assert_eq!(report.sha256, hex(dropped), "cut={cut}");
            let file = report.quarantine.clone().unwrap();
            assert_eq!(quarantined(dir.path()), vec![file.clone()], "cut={cut}");
            assert_eq!(std::fs::read(&file).unwrap(), dropped, "cut={cut}");
            assert_eq!(hex(&std::fs::read(&file).unwrap()), report.sha256);
        }

        // The repaired journal continues the original chain.
        assert_eq!(
            writer.append(&json!({"after":"repair"})).unwrap(),
            complete as u64 + 1,
            "cut={cut}"
        );
        drop(writer);
        assert_eq!(Journal::inspect_tail(&path, MAX).unwrap(), Tail::Clean);
        let rows = Journal::read(&path, MAX).unwrap();
        assert_eq!(rows.len(), complete + 1, "cut={cut}");
        assert_eq!(rows[complete].payload, json!({"after":"repair"}));
    }
}

#[test]
fn incomplete_header_is_never_repaired() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, _) = fixture(source.path());
    // A cut header is never a torn tail.
    for cut in 0..HEAD {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.wal");
        std::fs::write(&path, &bytes[..cut]).unwrap();
        for policy in [TailPolicy::Strict, TailPolicy::RepairTorn] {
            assert!(Journal::resume_with_policy(&path, MAX, policy, |_| Ok(())).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), &bytes[..cut]);
        assert!(quarantined(dir.path()).is_empty());
    }
}

fn assert_corrupt(dir: &Path, path: &Path, context: &str) {
    let before = std::fs::read(path).unwrap();
    assert!(
        matches!(
            Journal::inspect_tail(path, MAX).unwrap(),
            Tail::Corrupt { .. }
        ),
        "{context}"
    );
    for policy in [TailPolicy::Strict, TailPolicy::RepairTorn] {
        assert!(
            Journal::resume_with_policy(path, MAX, policy, |_| Ok(())).is_err(),
            "{context}"
        );
        let rows: Vec<_> = Journal::reader_with_policy(path, MAX, policy)
            .unwrap()
            .collect();
        assert!(rows.last().unwrap().is_err(), "{context}");
    }
    assert_eq!(std::fs::read(path).unwrap(), before, "{context}");
    assert!(quarantined(dir).is_empty(), "{context}");
}

#[test]
fn damage_before_the_final_frame_is_corrupt_under_every_policy() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, ends) = fixture(source.path());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.wal");
    let last = ends[ends.len() - 2];
    // Any single damaged byte in a complete frame, with or without a torn tail
    // behind it, is corruption: RepairTorn must not truncate it away.
    for tail in [bytes.len(), bytes.len() - 5, last + 2] {
        for index in 8..last {
            let mut damaged = bytes[..tail].to_vec();
            damaged[index] ^= 0x01;
            std::fs::write(&path, &damaged).unwrap();
            assert_corrupt(dir.path(), &path, &format!("tail={tail} index={index}"));
        }
    }
    // A complete final frame that fails its checksum is not a torn tail.
    for index in last..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[index] ^= 0x80;
        std::fs::write(&path, &damaged).unwrap();
        assert_corrupt(dir.path(), &path, &format!("final index={index}"));
    }
}

#[test]
fn inflated_length_prefix_is_not_mistaken_for_a_torn_tail() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, ends) = fixture(source.path());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inflated.wal");
    // A larger length makes complete frames look like one unfinished frame.
    // Dropping it would silently discard durable records.
    for (frame, &start) in ends[..ends.len() - 1].iter().enumerate() {
        let length = u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap());
        for grown in [length + 1, length + 37, MAX as u32] {
            let mut damaged = bytes.clone();
            damaged[start..start + 4].copy_from_slice(&grown.to_le_bytes());
            std::fs::write(&path, &damaged).unwrap();
            assert_corrupt(dir.path(), &path, &format!("frame={frame} grown={grown}"));
        }
    }
}

#[test]
fn foreign_bytes_after_the_last_frame_are_corrupt_not_torn() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, _) = fixture(source.path());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("foreign.wal");
    let mut plausible = 64u32.to_le_bytes().to_vec();
    plausible.extend_from_slice(b"{\"sequence\":999,\"previous_hash\":\"");
    for tail in [
        vec![0u8; 4],
        vec![0u8; 64],
        vec![0xff; 4],
        b"garbage!".to_vec(),
        plausible,
    ] {
        let mut damaged = bytes.clone();
        damaged.extend_from_slice(&tail);
        std::fs::write(&path, &damaged).unwrap();
        assert_corrupt(dir.path(), &path, &format!("tail={tail:?}"));
    }
}

#[test]
fn quarantine_is_idempotent_and_never_overwrites_other_evidence() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, ends) = fixture(source.path());
    let cut = ends[3] + 9;
    let dropped = &bytes[ends[3]..cut];

    // Crash after the quarantine copy but before truncation: retry succeeds.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.wal");
    std::fs::write(&path, &bytes[..cut]).unwrap();
    let (writer, first) =
        Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |_| Ok(())).unwrap();
    drop(writer);
    let first = first.unwrap();
    std::fs::write(&path, &bytes[..cut]).unwrap();
    let (writer, second) =
        Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |_| Ok(())).unwrap();
    drop(writer);
    assert_eq!(second.unwrap(), first);
    assert_eq!(quarantined(dir.path()).len(), 1);
    assert_eq!(
        std::fs::read(first.quarantine.as_ref().unwrap()).unwrap(),
        dropped
    );

    // A different file under the quarantine name blocks the repair entirely.
    std::fs::write(first.quarantine.as_ref().unwrap(), b"other evidence").unwrap();
    std::fs::write(&path, &bytes[..cut]).unwrap();
    assert!(Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |_| Ok(())).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), &bytes[..cut]);
    assert_eq!(
        std::fs::read(first.quarantine.as_ref().unwrap()).unwrap(),
        b"other evidence"
    );
}

#[test]
fn rejecting_visitor_prevents_repair() {
    let source = tempfile::tempdir().unwrap();
    let (_, bytes, ends) = fixture(source.path());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity.wal");
    let cut = ends[4] + 1;
    std::fs::write(&path, &bytes[..cut]).unwrap();
    assert!(
        Journal::resume_with_policy(&path, MAX, TailPolicy::RepairTorn, |record| {
            if record.sequence == 1 {
                return Err("identity mismatch".into());
            }
            Ok(())
        })
        .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), &bytes[..cut]);
    assert!(quarantined(dir.path()).is_empty());
}

#[test]
fn default_policy_is_strict() {
    assert_eq!(TailPolicy::default(), TailPolicy::Strict);
    assert_eq!(
        serde_json::from_str::<TailPolicy>("\"repair_torn\"").unwrap(),
        TailPolicy::RepairTorn
    );
}

/// Append until refused; returns the file length at the refusal.
fn fill(writer: &mut Journal, path: &Path, class: Class) -> (u64, String) {
    loop {
        let before = std::fs::read(path).unwrap();
        match writer.append_class(&json!({"fill":"record"}), class) {
            Ok(_) => assert!(std::fs::metadata(path).unwrap().len() > before.len() as u64),
            Err(refused) => {
                // Refusals are decided before any byte is written.
                assert_eq!(std::fs::read(path).unwrap(), before);
                return (before.len() as u64, refused);
            }
        }
    }
}

#[test]
fn byte_budget_reserves_room_for_safety_records() {
    // Larger than any frame written here; frame sizes vary with the chain hash.
    const FRAME: u64 = 512;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.wal");
    let mut writer = Journal::create(&path, MAX).unwrap();
    // Reserves are meaningless without a hard limit.
    assert!(writer.set_reserves(10, 5).is_err());
    writer.append(&"first").unwrap();
    let maximum = 40 * FRAME;
    let (soft, reserved) = (20 * FRAME, 8 * FRAME);
    writer.set_maximum_bytes(maximum).unwrap();
    assert!(writer.set_reserves(reserved, soft).is_err());
    assert!(writer.set_reserves(maximum + 1, 0).is_err());
    writer.set_reserves(soft, reserved).unwrap();
    assert!(writer.set_maximum_bytes(soft - 1).is_err());

    // Risk records stop at the soft watermark.
    let (length, refused) = fill(&mut writer, &path, Class::Risk);
    assert!(refused.contains("soft"), "{refused}");
    assert!(length <= maximum - soft && length + FRAME > maximum - soft);
    assert!(!writer.past_soft_watermark());

    // Routine records continue up to the safety reserve.
    let (length, refused) = fill(&mut writer, &path, Class::Routine);
    assert!(refused.contains("reserve"), "{refused}");
    assert!(length <= maximum - reserved && length + FRAME > maximum - reserved);
    assert!(writer.past_soft_watermark());
    assert!(writer.append_class(&"x", Class::Risk).is_err());
    assert!(writer.append(&json!({"fill":"record"})).is_err());

    // Safety records may use the reserve, up to the hard limit.
    let records = Journal::read(&path, MAX).unwrap().len();
    let (length, refused) = fill(&mut writer, &path, Class::Safety);
    assert_eq!(refused, "journal total byte budget exceeded");
    assert!(length <= maximum && length + FRAME > maximum);
    let admitted = Journal::read(&path, MAX).unwrap().len() - records;
    assert!(
        admitted >= 8,
        "reserve admitted only {admitted} safety records"
    );

    // Hard limit: every class is refused; the writer is not poisoned.
    for class in [Class::Risk, Class::Routine, Class::Safety] {
        let refused = writer
            .append_class(&json!({"fill":"record"}), class)
            .unwrap_err();
        assert_eq!(refused, "journal total byte budget exceeded");
    }
    assert_eq!(std::fs::metadata(&path).unwrap().len(), length);
    drop(writer);
    let records = Journal::read(&path, MAX).unwrap().len() as u64;

    // Limits are not stored in the file; a resumed writer re-applies them.
    let mut writer = Journal::resume_streaming(&path, MAX).unwrap();
    assert!(writer.set_maximum_bytes(length - 1).is_err());
    writer.set_maximum_bytes(maximum + FRAME).unwrap();
    writer.set_reserves(soft, reserved).unwrap();
    assert!(writer.past_soft_watermark());
    assert!(writer.append(&json!({"fill":"record"})).is_err());
    assert_eq!(
        writer
            .append_class(&json!({"fill":"record"}), Class::Safety)
            .unwrap(),
        records + 1
    );
}
