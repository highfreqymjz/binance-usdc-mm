Kraken Futures signing inputs. One `name value` pair per line; the value is
everything after the first space. The layout is ours; the values are verbatim.

- futures_rest_authent_inputs.txt: the "Authentication" section of
  https://docs.kraken.com/api/docs/guides/futures-rest (read 2026-11-12):
  the page's example `postData`, `Nonce` and `endpointPath`, and the
  before/after examples of its url-encoding note (`before` = the old method,
  "hash query string parameters before url-encoding"; `after` = the new
  method, "hashing the full, url-encoded URI component as it appears in the
  request"; the page says both are accepted for now and that the old one is
  to be phased out). The page gives NO resulting Authent value, and the
  example api_secret it shows was read back as 87 characters, which is not
  valid base64, so it is not used. Every Authent vector in the tests is
  therefore our own (computed with Python's hashlib/hmac/base64 following the
  page's five steps), not an official one.
- kraken_cli_sign_challenge.txt: the known-answer test
  `the_challenge_signature_matches_the_known_answer` in
  https://github.com/krakenfx/kraken-cli/blob/671cdd7f1483409f7b45554725f2a07ac5abd33f/crates/kraken-rest/src/futures/sign.rs
  (Kraken's official GitHub organisation, read 2026-11-12). `secret_bytes` is
  the plain secret the test base64-encodes before use; `challenge` and
  `signed` are its input and expected output. It exercises the same
  base64-decode / HMAC-SHA512 / base64-encode step that Authent uses, over
  SHA-256 of the challenge. The same repository has no known-answer test for
  Authent itself (its `the_authent_is_deterministic` only compares two runs).

Official sample code consulted for the algorithm (no result values in it):
`sign_message` in
https://github.com/CryptoFacilities/REST-v3-Python/blob/ee89b9b324335d5246e2f3da6b52485eb8391d50/cfRestApiV3.py
(strips a leading `/derivatives` from the endpoint, signs
`postData + nonce + endpoint`, nonce defaults to ""), and `Sign` in
https://github.com/krakenfx/api-go/blob/a8484bc5ec985fd5ce5bcc0580f659727d8f7603/pkg/derivatives/rest.go
(same order, also trims `/derivatives`).

Documentation samples, NOT live traffic; not verified against the real venue.
