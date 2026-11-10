Owner: Codex implementation, independent tests open for Fable to claim. Coordination: #5.

Audit FINAL_SYSTEM_DESIGN sections 3-8, 14 and 16-17 against src/joint. The following historical defects must be checked against the actual current head; some have documented fixes. The merged checkpoint is not full production acceptance.

Concrete gaps found in source:
- market.rs clips a cancellation mark with min(mark.quantity, external quantity) and turns a cancellation on a missing level into a self event. Specify and implement the state-conditioned mark law, including its normalizer in both simulation and aggregate/exact likelihood. Reject unsupported paths rather than silently changing economic marks.
- Validate externally deserialized belief/memory dimensions, weights, retained history and parameter versions before indexing; failed updates must remain atomic.
- Sparse CTMC probability truncation is not a reward-unit error certificate. Codex is adding a separate reward bound and independent high-reward analytic regression.
- Audit ACK/private delivery order, generations, simultaneous commands and initial pending reachability; sequential replace and overlapping replace must retain different prefix constraints.
- Test filtering and prediction against the SAME hidden/market transition kernel, including parameter switching and delayed source-state conditioning.

Acceptance: counterexamples that fail the checkpoint, analytic/finite-state reference or independent brute force, explicit numerical versus statistical/model errors, posterior/support sensitivity, full checks and updated status. Do not mark the architecture complete based on tests of isolated operators.
