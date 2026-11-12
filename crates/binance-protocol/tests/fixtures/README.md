Binance USDⓈ-M Futures signing example, from the official documentation.

- general_info_hmac.txt: the section "SIGNED Endpoint Examples for POST
  /fapi/v1/order - HMAC Keys" of
  https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info
  (read 2026-11-12). One `name value` pair per line; the value is everything
  after the first space. `apiKey` and `secretKey` are the page's key table;
  `example1.totalParams` is the query string of "Example 1: As a query
  string" (Example 2 sends the same string as the request body and shows the
  same signature); `example3.totalParams` is the concatenated input of
  "Example 3: Mixed query string and request body", including the page's
  own space after `timestamp=` and the missing `&` before `quantity`, which
  the page points out. The signatures are the pages' `(stdin)=` outputs.
  Nothing was changed; the layout of one value per line is ours.
  Cross-check: `echo -n "<totalParams>" | openssl dgst -sha256 -hmac
  "<secretKey>"` gives the listed signatures (run 2026-11-12).

Documentation samples, NOT live traffic; not verified against the real venue.
