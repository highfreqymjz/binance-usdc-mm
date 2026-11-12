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

Documentation examples, not responses captured from a live or demo account.
