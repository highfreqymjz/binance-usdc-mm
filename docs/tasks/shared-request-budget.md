# Shared request accounting contract

Owner: Codex; issue #17. Base: foundation PR #12 / 51ba73f. Branch: codex/shared-request-budget. This is an independent library for the #14 transport adapter; it is not wired to live sends and does not itself provide durability or retry authorization.

## Inputs and scope

- Versioned dimensions/capacities/window widths from verified endpoint/account capabilities: e.g. IP weight, account order windows and connection messages. No venue quota values or endpoint costs are hardcoded.
- A bounded **server accounting time** interval, derived by the adapter from clock/transport/signing-validity evidence. Do not pass uncalibrated local wall or monotonic time as venue time.
- Complete per-dimension counter baselines for every possible accounting window. Missing evidence fails closed. Counter headers without enough timing evidence must not be assigned an invented window.
- One shared instance per mutually shared scope. All REST/WS callers must use it. Unmanaged external users of the same account/IP require separate scope-control/reconciliation; this library cannot predict their future traffic.
- `protect` is the additional, not-yet-reserved cost of a concrete recovery plan. It is not a fixed percentage. When a planned cancellation is actually reserved, the caller updates the remaining plan explicitly; arbitrary safety queries do not automatically reduce unrelated contingency demand.

## State transitions

`reserve` atomically debits every affected dimension/window and returns a persistent serial. A time interval crossing a boundary is charged in every possible bucket. `begin_attempt` checks version, serial, signing/send domain, current counters, cooldown and current protected demand, then converts reserved to attempted. The adapter must commit this state and the matching command's send attempt together to WAL before any socket write.

Only `Prepared` can be abandoned/refunded. Attempted, UNKNOWN, successful and definitively rejected requests keep their debit because the exchange may count rejected requests too. `resolve` refers to transport-result ambiguity only; it cannot release an exchange order's exposure.

Observed counters and local attempts have unidentifiable overlap unless protocol evidence proves inclusion. This implementation keeps `observed + local_attempted + reserved` as a conservative accounting bound instead of guessing a subtraction. It may reduce useful request capacity until a window ends; expose this constraint rather than describe it as a precise posterior or an optimum. Headers that decrease do not reduce the bound.

Windows expire only when their end is at/before the proven server-time lower bound. Completed transport identities can then retire. UNKNOWN cannot retire automatically. Persistent serials prevent a late response for an old identity from affecting a reused display name. Bounded identity capacity fails closed rather than discarding unknown history.

Deserialization always resets readiness. Reconcile current evidence before sending again. Capacity-only rule updates preserve debits, invalidate readiness and old permits. A changed set of dimensions/window widths requires a separately audited accounting-epoch migration; the current component rejects it rather than silently reinterpreting retained counters.

## Transport integration still required (#14)

Capability lookup and exact costs, calibrated time interval, durable mutation with command generation, actual network dispatch, counter/status header parsing, 429/418 cooldown evidence and process fencing. The limiter does not bypass a ban for safety requests. ReduceOnly/account rules and order UNKNOWN handling remain independent safety requirements.

## Tests

Eleven request-budget tests: multi-scope atomic admission; boundary uncertainty; UNKNOWN/rejection retention; conservative response-counter merge; restart/limit updates; cooldown; changing recovery footprint; overflow/malformed/capacity failures; finite reference enumeration (4,800 cases); differing window sizes/missing baselines; safe retirement and stale-serial isolation.
