# Reviewed integration candidate - 2026-11-08

User requested code review followed by merging. This candidate integrates the reviewed heads of #3 (eaaba95), #4 (50fb67c), #10 (b917dbb), #11 (f7942cb), #12 (51ba73f) and #18 (7ac7620). Their original commits/ancestry are retained; no WIP backup or active developer worktree is included. This records this Codex review and reproducible integration validation, not independent production/account acceptance.

## Review and conflict resolutions

1. Kept the CI action pins/read-only permissions, patched TLS lock versions, imbl dependencies, both sets of validation history and offline CLI smoke tests.
2. Combined persistent state maps and the active-order index with safety/command-generation fields. StateWire explicitly roundtrips safety, reduce-only identities, command generations and receipts. New terminal results and emergency intents update the same derived active index; restored indexes derive from primary order facts. Growing safety charge/reservation maps also use structural sharing.
3. Preserved state-conditioned cancellation normalization in sampling, exposure likelihood, physical mechanics and CTMC, plus the separate CTMC reward truncation bound. A zero-jump propagation overflow previously returned success with infinite reward; it now fails explicitly.
4. Request-budget restoration previously could omit reservation buckets/windows. Before a transactional operation, the component now validates dimensions, serial uniqueness, time-domain windows and debit totals against retained reservation states. Malformed restored data cannot gain readiness or silently skip debit accounting.
5. Latest stable CI deprecated atomic fetch_update; replaced it with an equivalent MSRV-compatible checked CAS reservation loop and retained deny-warnings validation.
6. CI explicitly installs Zstd for the actual archive tests introduced by the foundation, instead of assuming a runner happens to include it.

## Evidence

- `cargo test --locked --workspace`: 112 passed; one manual performance test excluded by its existing ignore attribute.
- Four new integration regressions cover safety/receipt roundtrip, terminal-command active indexing, corrupt budget snapshots and zero-jump CTMC overflow.
- `cargo test --locked --release --test state_scaling -- --ignored --nocapture`: manual complexity gate passed for 1k/20k/100k historical orders, 1,000 cycles per case. This is a Darwin arm64 development run on rustc 1.98; CPU model was unavailable in the sandbox. It is not a production latency/capacity claim.
- fmt, all-target clippy with warnings denied, `cargo doc` with warnings denied, release workspace build, offline CLI smoke and diff checks passed.
- Stable/MSRV1.94 and dependency audit must also pass the candidate GitHub workflow before merge. Exact candidate head/check status is recorded in its PR; local rustc is 1.98.

## Boundaries

Main integration does not turn the offline kernel or local safety controller into a live execution system. Private/REST reconciliation, actual authenticated send/WAL binding, watchdog takeover, continuous/cloud archives and account evidence remain #13-#16/#6/#9. No live orders, credentials, cloud uploads or automatic activation are part of this merge. The two WIP backup branches remain separate unvalidated snapshots and may already lag ongoing development.
