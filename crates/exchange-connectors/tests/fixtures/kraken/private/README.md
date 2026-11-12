Private feed frames copied verbatim from the official Kraken Futures
WebSocket v1 documentation, retrieved 2026-11-11. Each file is the body of one
`json` example block on the page, unchanged (no comments or placeholders were
present, so nothing was edited); only a trailing newline was added.

The pages were fetched from the `.md` form of each page (the HTML URL
`https://docs.kraken.com/api/docs/futures-api/websocket/<feed>` redirects to
`https://docs.kraken.com/exchange/api-reference/futures-websocket/<feed>`).

- fills_snapshot.json ("Example: Snapshot"; the page has no separate delta
  example): https://docs.kraken.com/exchange/api-reference/futures-websocket/fills
- open_positions.json (the only data example; the page documents a single
  "Response Snapshot" whose `feed` is `open_positions`, with no
  `open_positions_snapshot` variant):
  https://docs.kraken.com/exchange/api-reference/futures-websocket/open_position
- open_orders_snapshot.json, open_orders_new.json ("Example: New Order"),
  open_orders_cancelled.json ("Example: Cancelled Order"):
  https://docs.kraken.com/exchange/api-reference/futures-websocket/open_orders
- balances_snapshot.json, balances_holding_wallet_delta.json,
  balances_multi_collateral_delta.json, balances_single_collateral_delta.json:
  https://docs.kraken.com/exchange/api-reference/futures-websocket/balances

These are documentation examples, not frames captured from a live or demo
connection: tests built on them are not evidence that the live feed has this
shape.
