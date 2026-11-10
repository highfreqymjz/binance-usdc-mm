Owner: open for Fable to claim after interface review; Codex owns model Proposal integration. Coordination: #5.

Finish the execution foundation per FINAL_SYSTEM_DESIGN sections 3-4, 13 and 15-16. Build an endpoint/capability fixture matrix, exact fees/funding/margin/account semantics, REST/private reconciliation, serialized execution and durable ACK gates. Preserve PR #4 runtime scalability changes and coordinate append/group-commit work on the capture branch.

Required interfaces: immutable facts and versions to inference; Proposal execution DAG and per-prefix reservations to safety; actual outcomes and recovery evidence back to facts. Model probabilities cannot release UNKNOWN exposure. Old/new native amendments are mutually exclusive; overlap cancel+new can both fill. Cancellation must remain available when risk-increasing actions are blocked.

Acceptance: synthetic endpoint fixtures and all crash locations (before/after intent durability, partial socket writes, lost ACK, duplicate/out-of-order fills, rule changes), all plan prefixes, fee-late quantity-first accounting, isolated collateral transfer UNKNOWN, mode/lease/fencing and rate limits. No live sends or credentials needed for development. Publish interface proposal and file ownership before code. Keep incomplete endpoints closed rather than implementing success stubs.
