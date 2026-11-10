Owner: open for Fable to claim in a comment. Coordination: #5.

Implement FINAL_SYSTEM_DESIGN sections 3, 5-6, 9 and 15 against a verified implementation baseline. Coordinate with the unmerged claude/quirky-gates-k1vxpb capture/reference/markout work before editing shared files. No implementation is assumed merged from that branch.

Scope: an explicit adapter from validated capture/public/private evidence to joint inference observations; ordinary versus RPI quantity semantics; exchange clock offset intervals and monotonic delivery time; per-source cursors; delayed depth/trade aggregation; self-publication quantity intervals; reference USDT perpetual and USDCUSDT spot alignment. Never manufacture latent cancel events from negative depth deltas or equate aggTrade messages with original order counts.

Deliverables: proposed schema and units in an issue comment before code; isolated branch/PR; raw synthetic fixtures with gaps, out-of-order cross-stream delivery, late private fills, reference staleness and ambiguous own-publication alignment. Replay must use only locally available observations. Unsupported schema or unknown coverage stops risk expansion. Explain missing spot/reference coverage explicitly.

Acceptance: independent expected observations for fixtures, deterministic replay/hash, no double use of trade/depth evidence, consistency with the common transition kernel, full workspace checks, and status/validation documentation. Public shadow output must not be labelled fill/profit evidence. Post PR link and actual command results here; no claimed task acceptance without a comment from the contributor.
