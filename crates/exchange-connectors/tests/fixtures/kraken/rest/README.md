REST response examples from the official Kraken Futures API reference,
retrieved 2026-11-11. The pages embed the OpenAPI document
(https://docs.kraken.com/openapi/futures-rest.yaml), whose examples are YAML;
each file here is that example's `value` written as JSON, with every key, value
and number literal copied as written there (YAML single-quoted strings become
JSON strings, bare scalars stay JSON numbers, `null` stays `null`). Nothing
else was changed.

- openpositions.json (`OpenPositionsSuccessExample`):
  https://docs.kraken.com/api-reference/account-information/get-open-positions.md
- accounts.json (`AccountsExample`):
  https://docs.kraken.com/api-reference/account-information/get-wallets.md
- cancelallordersafter.json (`CancelAllOrdersAfterSuccessExample`, retrieved
  2026-11-12; the request it answers has `timeout=60`, the page's recommended
  value): https://docs.kraken.com/api-reference/order-management/dead-mans-switch.md
  The page states no tolerance between `triggerTime - currentTime` and the
  requested timeout, and no timestamp precision; its only example differs by
  exactly the timeout.

Documentation examples, not responses captured from a live or demo account.
