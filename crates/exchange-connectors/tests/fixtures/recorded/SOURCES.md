# Recorded public messages (real, excerpted)

Lines copied unchanged, in recorded order, from `tools/market-census/record_l2.py`
recordings. Each data line is `{"c","w","m","r":<verbatim venue message>}`.

| file | source recording (sha256) | kept |
|---|---|---|
| `kf-20261113-01-r1794533385-PF_XMRUSD-excerpt.ndjson` | `~/Projects/kraken-census/l2/run1/kf/kf-20261113-01-r1794533385.ndjson.gz` (`02d0925b7ea568abb498f54d1e606ab939e7073e72ffa243ae0347444c458a58`), Kraken Futures `wss://futures.kraken.com/ws/v1`, recorded on this machine 2026-11-13 01:29 UTC | first 5 markers; every PF_XMRUSD message and the first 2 heartbeats among the first 400,000 lines until 300 `book`-feed lines (299 deltas + the ack); other products removed |
| `bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson` | `~/Projects/kraken-census/l2/server-sample/bn-20261113-03-r1794538881.ndjson.gz` (`6f1f0798ee9f768fce7870bcd1339c61627e379ca43fab82a94680d412338fb2`), Binance USD-M `wss://fstream.binance.com/stream`, recorded on a server 2026-11-13 03:01 UTC | connection markers, the subscription ack, DOGEUSDC REST snapshot marker, every DOGEUSDC depthUpdate up to the 12th after the snapshot, 7 DOGEUSDC bookTicker; same content as `tools/market-census/tests/fixtures/l2/bn-...-DOGEUSDC-excerpt.ndjson.gz` |
