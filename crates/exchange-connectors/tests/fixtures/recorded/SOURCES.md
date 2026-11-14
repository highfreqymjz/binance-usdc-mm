# Recorded public messages (real, excerpted)

Lines copied unchanged, in recorded order, from `tools/market-census/record_l2.py`
recordings. Each data line is `{"c","w","m","r":<verbatim venue message>}`.

| file | source recording (sha256) | kept |
|---|---|---|
| `bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson` | `bn-20261113-03-r1794538881.ndjson.gz` (`6f1f0798ee9f768fce7870bcd1339c61627e379ca43fab82a94680d412338fb2`), Binance USD-M `wss://fstream.binance.com/stream`, recorded on a server 2026-11-13 03:01 UTC | connection markers, the subscription ack, DOGEUSDC REST snapshot marker, every DOGEUSDC depthUpdate up to the 12th after the snapshot, 7 DOGEUSDC bookTicker; same content as `tools/market-census/tests/fixtures/l2/bn-...-DOGEUSDC-excerpt.ndjson.gz` |
