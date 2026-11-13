//! Execution fault closure (external acceptance list T07): the client
//! process is killed at each boundary of one risk-increasing order and the
//! service is restarted (`--resume`) on the same WALs, against the same
//! Binance double, until it has reconciled.
//!
//! The kill is real for what a restart can observe. At the boundary the
//! client's files (core WAL, evidence WAL, authority lease) are copied byte
//! for byte as they are on disk at that instant, while the double's state
//! lock holds every request of the client; at the same instant the double
//! is partitioned from the client (every later request is reset unexecuted,
//! every stream connection ends). The old process then never reaches the
//! venue again, and nothing it does to its own files afterwards is used:
//! the restart starts from the copy, in a new directory, and its Driver and
//! kernel are new objects. No kernel state is edited by hand. The part of
//! the copy that may not have been fsynced is tested both ways: kept as
//! written ("retained"), and cut ("truncated") down to the last frame whose
//! durability an external effect waited for (the attempt of the last write
//! the venue received), or, before a send, down to before the attempt.
//!
//! Loopback double and in-process runs; NOT VERIFIED AGAINST THE LIVE
//! VENUE, not production evidence.
use super::*;
use crate::venue_double::binance::{KillAt, KillMode};

/// How much of the copied core WAL survives the kill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// Every byte written, fsynced or not (a process kill keeps the page
    /// cache).
    Retained,
    /// Frames after the last write-attempt frame are lost (written, not yet
    /// fsynced, power lost): what the venue received still has its attempt.
    CutAfterLastSend,
    /// The attempt of the order write itself is lost: it was written but
    /// its fsync had not completed, so the write was never sent.
    CutBeforeAttempt,
}

/// Byte offsets and payloads of the frames of one WAL segment
/// (`mm_core::journal`: `u32 LE length | JSON | SHA-256`).
fn frames(bytes: &[u8]) -> Vec<(usize, serde_json::Value)> {
    let head = if bytes.starts_with(b"BMMWAL01") {
        8
    } else {
        48
    };
    let mut at = head;
    let mut out = vec![];
    while at + 4 <= bytes.len() {
        let length = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let end = at + 4 + length + 32;
        if end > bytes.len() {
            break;
        }
        let record: serde_json::Value = serde_json::from_slice(&bytes[at + 4..at + 4 + length])
            .unwrap_or(serde_json::Value::Null);
        out.push((at, record));
        at = end;
    }
    out
}
fn payload_key(record: &serde_json::Value) -> String {
    record["payload"]
        .as_object()
        .and_then(|o| o.keys().next().cloned())
        .unwrap_or_default()
}
/// A frame a write to the venue waited on: an order write's attempt, or a
/// deadman renewal's.
fn send_boundary(record: &serde_json::Value) -> bool {
    match payload_key(record).as_str() {
        "Attempt" => true,
        "ServiceAttempt" => record["payload"]["ServiceAttempt"]["kind"] == "Deadman",
        _ => false,
    }
}
/// Applies `tail` to the copied core WAL (one segment: the runs are short).
fn cut(core_wal: &Path, tail: Tail) {
    if tail == Tail::Retained {
        return;
    }
    let bytes = std::fs::read(core_wal).unwrap();
    let frames = frames(&bytes);
    let end = match tail {
        Tail::Retained => unreachable!(),
        Tail::CutAfterLastSend => {
            let last = frames
                .iter()
                .rposition(|(_, r)| send_boundary(r))
                .expect("no send boundary");
            frames.get(last + 1).map_or(bytes.len(), |(at, _)| *at)
        }
        Tail::CutBeforeAttempt => {
            frames
                .iter()
                .find(|(_, r)| {
                    payload_key(r) == "Attempt" && r["payload"]["Attempt"]["command_id"] == 1
                })
                .expect("no attempt of command 1")
                .0
        }
    };
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(core_wal)
        .unwrap();
    file.set_len(end as u64).unwrap();
    file.sync_all().unwrap();
}

/// Copies the client's files in `dir` (`config`'s layout: core WAL,
/// evidence WAL, authority) as they are now into `dir/killed`.
fn snapshot(dir: &Path) {
    let into = dir.join("killed");
    std::fs::create_dir_all(&into).unwrap();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["core.wal", "raw.wal", "authority"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            copy_present(&entry.path(), &into.join(&name));
        }
    }
}
/// Copies `from` (a file or a tree) as it is now; a file the live service
/// removes or renames meanwhile (a checkpoint temporary) is not copied,
/// as it would not be on disk either.
fn copy_present(from: &Path, to: &Path) {
    if from.is_dir() {
        let _ = std::fs::create_dir_all(to);
        let Ok(entries) = std::fs::read_dir(from) else {
            return;
        };
        for entry in entries.flatten() {
            copy_present(&entry.path(), &to.join(entry.file_name()));
        }
    } else if let Err(e) = std::fs::copy(from, to) {
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{from:?}: {e}");
    }
}
/// The directory of the run a kill copies, known from its first write.
type Killed = Arc<std::sync::OnceLock<PathBuf>>;
fn snapshot_hook(killed: &Killed) -> Arc<dyn Fn() + Send + Sync> {
    let killed = killed.clone();
    Arc::new(move || snapshot(killed.get().expect("kill before the run's first write")))
}

/// A quoting run whose bid of `lots` is set up by `setup`; `kill` arms a
/// kill at a write (`KillAt`) with the snapshot hook. Returns the run and
/// where its kill copy goes.
fn quoting_until_bid(
    lots: i64,
    setup: impl Fn(&Binance),
    kill: Option<(&str, &str, KillMode)>,
) -> (Run, PathBuf, Killed) {
    let killed: Killed = Arc::default();
    let hook = snapshot_hook(&killed);
    let learn = {
        let killed = killed.clone();
        Arc::new(move |_: &Logged, _: &AtomicBool, stop_file: &Path| {
            let _ = killed.set(stop_file.parent().unwrap().to_path_buf());
        }) as PostHook
    };
    let run = quoting_run(
        lots,
        |v| {
            setup(v);
            if let Some((method, path, mode)) = kill {
                v.state.lock().unwrap().kill_at = Some(KillAt {
                    method: method.into(),
                    path: path.into(),
                    mode,
                    snapshot: hook.clone(),
                });
            }
        },
        |_| {},
        Some(learn),
    );
    let into = run.dir.path().join("killed");
    assert_eq!(killed.get(), Some(&run.dir.path().to_path_buf()));
    (run, into, killed)
}

/// After the kill: the old process (partitioned, its files no longer used)
/// is stopped and dropped; the copy, cut to `tail`, is restarted with
/// `--resume` in a new directory against the healed double.
fn restart(old: Run, killed: &Path, tail: Tail) -> (Run, u64) {
    assert!(killed.join("core.wal").exists(), "the kill copied nothing");
    let venue = old.venue.clone();
    let config = clone_config(&old.config);
    // Whatever the old process does now cannot reach the venue. Its
    // directory (holding the copy) lives until the copy is moved.
    let gone = old.finish();
    let copy = tempfile::tempdir().unwrap();
    copy_dir(killed, copy.path());
    drop(gone);
    venue.heal();
    // As a supervisor does: the restart is refused while the killed
    // process's writer lease may still be valid (`Authority::acquire`, on
    // the shared monotonic clock), and tried again until it has expired.
    // Each try starts from the same copy.
    let started = Instant::now();
    loop {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(copy.path(), dir.path());
        let mut config = clone_config(&config);
        let base = dir.path();
        config.core_wal = base.join("core.wal");
        config.evidence_wal = base.join("raw.wal");
        config.stop_file = base.join("stop");
        config.runlog = Some(
            serde_json::from_value(serde_json::json!({"directory": base.join("runlog")})).unwrap(),
        );
        config.execution.as_mut().unwrap().authority = base.join("authority");
        // A copy taken while a frame was being written has a torn final
        // frame; the operator's repair policy (`wal_tail_policy`) drops it.
        config.wal_tail_policy = mm_core::journal::TailPolicy::RepairTorn;
        config.validate().unwrap();
        cut(&config.core_wal, tail);
        let restarted_ms = wall_ms();
        let mut run = Run::resume(venue.clone(), dir, config);
        // Refused at once, or running.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !run.handle.as_ref().unwrap().is_finished() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !run.handle.as_ref().unwrap().is_finished() {
            return (run, restarted_ms);
        }
        let result = run.handle.take().unwrap().join().unwrap();
        match result {
            Err(e) if e == "prior writer lease has not provably expired" => {
                assert!(
                    started.elapsed() < Duration::from_secs(60),
                    "the killed lease never expired"
                );
                std::thread::sleep(Duration::from_millis(500));
            }
            other => panic!(
                "restart failed: {:?}\n{}",
                other.map(|r| summary(&r)),
                run.diagnostics()
            ),
        }
    }
}

/// Waits until the restarted service has settled: no order command left
/// attempted or unknown and a full reconciliation completed after the
/// restart; or, for a write whose outcome nothing can prove, two full
/// cycles that still find it unresolved.
fn settle(run: &mut Run) {
    run.wait_with("the restarted service reconciled", |run| {
        let lines = runlog_lines(run.dir.path());
        let unresolved = lines
            .iter()
            .filter(|l| {
                l["reason"] == "recovery_mismatch"
                    && l["detail"]
                        .as_str()
                        .is_some_and(|d| d.contains("missing_known_order"))
            })
            .count()
            >= 2;
        let reconciled = completions(&lines).iter().any(|(light, _)| !light)
            && peek(run).is_some_and(|e| {
                e.state().commands.values().all(|c| {
                    !matches!(
                        c.status,
                        mm_core::engine::CommandStatus::Unknown
                            | mm_core::engine::CommandStatus::Attempted
                    )
                }) && e.state().orders.values().all(|o| o.order.terminal)
            });
        unresolved || reconciled
    });
}

/// The invariants of every kill and restart:
/// - no second risk-increasing order: at most one non-reduce-only
///   placement ever reached the venue (`exactly`: one did), none after the
///   restart;
/// - every order, execution and fee of ours at the venue is in the kernel:
///   the same fills and executed quantity per order, each fill once with
///   the venue's side, quantity, price and commission to 1e-18, the order
///   terminal when the venue's is;
/// - an order write whose outcome is unknown is kept as possibly live (its
///   order not terminal, the account locked) until terminal evidence;
/// - ledger cash equals the venue wallet less the position cost, exact to
///   the atom; the position equals the venue's.
fn assert_closed(finished: &Finished, restarted_ms: u64, exactly_one: bool) {
    use mm_core::engine::CommandStatus;
    let log = finished.venue.log();
    let risk: Vec<&Logged> = log
        .iter()
        .filter(|l| {
            l.method == "POST"
                && l.path == "/fapi/v1/order"
                && l.parameters.get("reduceOnly").is_none_or(|r| r != "true")
        })
        .collect();
    assert!(
        risk.len() <= 1,
        "second risk-increasing order\n{}",
        finished.diagnostics
    );
    if exactly_one {
        assert_eq!(risk.len(), 1, "{}", finished.diagnostics);
    }
    assert!(
        risk.iter().all(|l| l.at_ms < restarted_ms),
        "a placement after the restart\n{}",
        finished.diagnostics
    );
    let engine = finished.engine();
    let state = engine.state();
    let venue = finished.venue.state.lock().unwrap();
    // Orders: every venue order of ours, by its client id.
    for order in venue
        .orders
        .values()
        .filter(|o| o.client_id.starts_with("mm"))
    {
        let id = u64::from_str_radix(&order.client_id[18..], 16).unwrap();
        let kernel = state
            .orders
            .get(&id)
            .unwrap_or_else(|| panic!("venue order {id} missing\n{}", finished.diagnostics));
        assert_eq!(
            kernel.order.filled, order.executed,
            "order {id}\n{}",
            finished.diagnostics
        );
        if !matches!(order.status, "NEW" | "PARTIALLY_FILLED") {
            assert!(
                kernel.order.terminal,
                "order {id}\n{}",
                finished.diagnostics
            );
        }
    }
    // Fills and fees, each once.
    let money = 10i128.pow(u32::from(finished.config.core.contract.money_decimals));
    let mut kernel: Vec<(i64, i64, i64, i128)> = kernel_trades(&engine)
        .iter()
        .map(|t| {
            let fee = i128::from(
                t["fee"]
                    .as_i64()
                    .unwrap_or_else(|| panic!("fee unknown: {t}\n{}", finished.diagnostics)),
            );
            let residual = i128::from(t["fee_residual"].as_i64().unwrap_or(0));
            (
                t["side"].as_i64().unwrap(),
                t["quantity"].as_i64().unwrap(),
                t["price"].as_i64().unwrap(),
                fee * (10i128.pow(18) / money) + residual,
            )
        })
        .collect();
    let mut booked: Vec<(i64, i64, i64, i128)> = venue
        .trades
        .iter()
        .map(|t| {
            (
                i64::from(t.side),
                t.quantity,
                t.price,
                t.commission * 10i128.pow(10),
            )
        })
        .collect();
    kernel.sort();
    booked.sort();
    assert_eq!(kernel, booked, "{}", finished.diagnostics);
    assert_eq!(state.ledger.position, venue.position);
    let kernel_cash =
        state.ledger.cash_product_atoms * (10i128.pow(18) / money) - state.ledger.fee_residual();
    let venue_cash = venue.wallet * 10i128.pow(10) - venue.cost * 10i128.pow(14);
    assert_eq!(kernel_cash, venue_cash, "{}", finished.diagnostics);
    // Unknown outcomes stay possible: never closed without evidence.
    for (id, intent) in &state.commands {
        if intent.status == CommandStatus::Unknown {
            let target = match &intent.command.action {
                mm_core::joint::control::Action::Post { key, .. }
                | mm_core::joint::control::Action::Cancel { key }
                | mm_core::joint::control::Action::Amend { key, .. } => key.id,
                mm_core::joint::control::Action::Reduce { .. } => *id,
            };
            assert!(
                !state.orders[&target].order.terminal,
                "unknown command {id} closed its order\n{}",
                finished.diagnostics
            );
            assert!(
                state.halted.contains("reconciliation_required"),
                "{}",
                finished.diagnostics
            );
        }
    }
    drop(venue);
    assert!(finished.venue.verified_all_signed());
    assert_no(finished, &["halt_driver_failure"]);
    let reasons = finished.runlog_reasons();
    assert!(
        reasons.iter().any(|r| r == "resume_after_unclean_stop"),
        "{}",
        finished.diagnostics
    );
}

/// A kill at the receipt of the first `method path` write, a restart from
/// the copy cut to `tail`, settled and checked.
fn killed_at_write(
    lots: i64,
    setup: impl Fn(&Binance),
    method: &str,
    path: &str,
    mode: KillMode,
    tail: Tail,
    exactly_one: bool,
) -> Finished {
    let (mut run, into, _) = quoting_until_bid(lots, setup, Some((method, path, mode)));
    run.wait("the kill", |v| v.state.lock().unwrap().partitioned);
    // The copy is at the boundary: the killed write's command attempted,
    // with no receipt (a resume reports an attempt in flight unknown).
    let inspect = tempfile::tempdir().unwrap();
    copy_dir(&into, inspect.path());
    let state = Engine::resume_report(
        &inspect.path().join("core.wal"),
        run.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .unwrap()
    .engine
    .state()
    .clone();
    let action = if method == "POST" { "Post" } else { "Cancel" };
    let at_boundary = state.commands.values().any(|c| {
        matches!(
            c.status,
            mm_core::engine::CommandStatus::Attempted | mm_core::engine::CommandStatus::Unknown
        ) && c.receipt.is_none()
            && serde_json::to_value(&c.command.action)
                .unwrap()
                .get(action)
                .is_some()
    });
    assert!(at_boundary, "{:?}\n{}", state.commands, run.diagnostics());
    let (mut restarted, at) = restart(run, &into, tail);
    settle(&mut restarted);
    let finished = restarted.finish();
    assert_closed(&finished, at, exactly_one);
    finished
}

/// (a) The order write's attempt was written to the core WAL but its fsync
/// had not completed: the write was never sent, and the attempt's bytes
/// are lost. The restarted kernel has no attempt: nothing is unknown,
/// nothing at the venue, nothing placed again. (The same bytes retained
/// are case (b): a process kill keeps written bytes whether or not their
/// fsync completed.)
#[test]
fn e2e_kill_a_attempt_not_fsynced_truncated_unverified_live() {
    let finished = killed_at_write(
        1,
        |_| {},
        "POST",
        "/fapi/v1/order",
        KillMode::BeforeExecution,
        Tail::CutBeforeAttempt,
        false,
    );
    assert!(venue_orders(&finished).is_empty());
    let engine = finished.engine();
    assert!(
        engine
            .state()
            .commands
            .values()
            .all(|c| c.status != mm_core::engine::CommandStatus::Attempted
                && c.status != mm_core::engine::CommandStatus::Unknown),
        "{}",
        finished.diagnostics
    );
}

/// (b) The attempt is durable, the write was not sent (it never reached
/// the matching engine). After the restart the write is unknown: possibly
/// live, the account locked, never placed again (a not-found answer is no
/// proof either way).
fn kill_b(tail: Tail) {
    let finished = killed_at_write(
        1,
        |_| {},
        "POST",
        "/fapi/v1/order",
        KillMode::BeforeExecution,
        tail,
        true,
    );
    assert!(venue_orders(&finished).is_empty());
    let engine = finished.engine();
    assert_eq!(
        engine.state().commands[&1].status,
        mm_core::engine::CommandStatus::Unknown,
        "{}",
        finished.diagnostics
    );
    assert!(!finished.report().clean_shutdown);
}
#[test]
fn e2e_kill_b_attempt_durable_not_sent_retained_unverified_live() {
    kill_b(Tail::Retained);
}
#[test]
fn e2e_kill_b_attempt_durable_not_sent_truncated_unverified_live() {
    kill_b(Tail::CutAfterLastSend);
}

/// (c) Sent and accepted by the venue (the bid rests), no answer before the
/// kill. The restarted kernel finds the order (open orders, history),
/// resolves the write, and its exit or the venue countdown ends it.
fn kill_c(tail: Tail) {
    killed_at_write(
        1,
        |_| {},
        "POST",
        "/fapi/v1/order",
        KillMode::AfterExecution,
        tail,
        true,
    );
}
#[test]
fn e2e_kill_c_sent_accepted_unanswered_retained_unverified_live() {
    kill_c(Tail::Retained);
}
#[test]
fn e2e_kill_c_sent_accepted_unanswered_truncated_unverified_live() {
    kill_c(Tail::CutAfterLastSend);
}

/// (d) The venue's answer (the acknowledgement) reached the client, which
/// was killed before the answer's record was durable.
fn kill_d(tail: Tail) {
    killed_at_write(
        1,
        |_| {},
        "POST",
        "/fapi/v1/order",
        KillMode::AfterAnswer,
        tail,
        true,
    );
}
#[test]
fn e2e_kill_d_answered_not_durable_retained_unverified_live() {
    kill_d(Tail::Retained);
}
#[test]
fn e2e_kill_d_answered_not_durable_truncated_unverified_live() {
    kill_d(Tail::CutAfterLastSend);
}

/// (e) before: a bid of two lots rests (acknowledged, durable); as its
/// cancel arrives the client is killed and the venue fills one lot instead
/// (the cancel never executes): the partial fill's message never reaches
/// the client. The restarted kernel books it from history with its fee.
fn kill_e_before(tail: Tail) {
    let finished = killed_at_write(
        2,
        |_| {},
        "DELETE",
        "/fapi/v1/order",
        KillMode::FillInstead(1),
        tail,
        true,
    );
    let venue = finished.venue.state.lock().unwrap();
    assert_eq!(venue.trades.len(), 1, "{}", finished.diagnostics);
}
#[test]
fn e2e_kill_e_before_partial_fill_message_retained_unverified_live() {
    kill_e_before(Tail::Retained);
}
#[test]
fn e2e_kill_e_before_partial_fill_message_truncated_unverified_live() {
    kill_e_before(Tail::CutAfterLastSend);
}

/// (e) after: a bid of two lots is filled one lot on acceptance; once the
/// kernel's WAL holds that fill, the client is killed.
fn kill_e_after(tail: Tail) {
    let (mut run, into, killed) =
        quoting_until_bid(2, |v| v.state.lock().unwrap().accept_parts = vec![1], None);
    run.wait_with("the partial fill on disk", |run| {
        peek(run).is_some_and(|e| {
            e.state()
                .orders
                .get(&1)
                .is_some_and(|o| o.order.filled == 1)
        })
    });
    run.venue.kill_now(&*snapshot_hook(&killed));
    let (mut restarted, at) = restart(run, &into, tail);
    settle(&mut restarted);
    let finished = restarted.finish();
    assert_closed(&finished, at, true);
}
#[test]
fn e2e_kill_e_after_partial_fill_message_retained_unverified_live() {
    kill_e_after(Tail::Retained);
}
#[test]
fn e2e_kill_e_after_partial_fill_message_truncated_unverified_live() {
    kill_e_after(Tail::CutAfterLastSend);
}

/// (f) The bid is filled in full on acceptance; the fast TRADE_LITE (no
/// fee) reaches the client and is booked, the ORDER_TRADE_UPDATE with the
/// commission is held back; the client is killed before it. The restarted
/// kernel takes the fee from history: no fill missing, no fee missing.
fn kill_f(tail: Tail) {
    let (mut run, into, killed) = quoting_until_bid(
        1,
        |v| {
            let mut s = v.state.lock().unwrap();
            s.fill_on_accept = true;
            s.trade_lite = true;
            s.hold_after_lite = true;
        },
        None,
    );
    run.wait_with("the fill without its fee on disk", |run| {
        peek(run).is_some_and(|e| e.state().ledger.position == 1)
    });
    run.venue.kill_now(&*snapshot_hook(&killed));
    let (mut restarted, at) = restart(run, &into, tail);
    settle(&mut restarted);
    let finished = restarted.finish();
    assert_closed(&finished, at, true);
    assert_eq!(finished.engine().state().ledger.position, 1);
}
#[test]
fn e2e_kill_f_filled_before_the_fee_message_retained_unverified_live() {
    kill_f(Tail::Retained);
}
#[test]
fn e2e_kill_f_filled_before_the_fee_message_truncated_unverified_live() {
    kill_f(Tail::CutAfterLastSend);
}

/// (g) The exit's cancel is sent and executed by the venue, unconfirmed
/// when the client is killed. The restarted kernel finds the order
/// cancelled and closes it; nothing is placed again.
fn kill_g(tail: Tail) {
    let finished = killed_at_write(
        1,
        |_| {},
        "DELETE",
        "/fapi/v1/order",
        KillMode::AfterExecution,
        tail,
        true,
    );
    let at_venue = venue_orders(&finished);
    assert_eq!(at_venue.len(), 1);
    assert_eq!(at_venue[0].status, "CANCELED");
}
#[test]
fn e2e_kill_g_cancel_sent_unconfirmed_retained_unverified_live() {
    kill_g(Tail::Retained);
}
#[test]
fn e2e_kill_g_cancel_sent_unconfirmed_truncated_unverified_live() {
    kill_g(Tail::CutAfterLastSend);
}
