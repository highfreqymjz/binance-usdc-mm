"""Forward-only paired bookTicker diagnostic. No credentials, order API or stored tape."""
import argparse
import asyncio
import json
import math
import time
import websockets


async def measure(seconds, arrival_ms, clock_error_ms):
    # Local wall clock is synchronized externally. T/E have millisecond
    # precision. Do not call an ambiguous event a post-arrival prediction.
    delays = {}
    post = post_hits = early = ambiguous = 0
    signed_bps = 0.0
    endpoint = "wss://fstream.binance.com/public/stream?streams=ethusdt@bookTicker/ethusdc@bookTicker"
    previous = {}
    count = {"ETHUSDT": 0, "ETHUSDC": 0}
    pending = None
    trials = hits = censored = 0
    async with websockets.connect(endpoint, max_queue=4, open_timeout=10) as ws:
        stop = asyncio.get_running_loop().time() + seconds
        while (left := stop - asyncio.get_running_loop().time()) > 0:
            try:
                raw = await asyncio.wait_for(ws.recv(), left)
                received_ns = time.time_ns()
                event = json.loads(raw)["data"]
            except asyncio.TimeoutError:
                break
            sym, seq, t = event["s"], event["u"], event["T"]
            bid, ask = float(event["b"]), float(event["a"])
            if not (0 < bid < ask and math.isfinite(ask)):
                raise ValueError("invalid touch")
            mid = (bid + ask) / 2
            old = previous.get(sym)
            if old and (seq <= old[0] or t < old[1]):
                censored += int(pending is not None)
                pending = None
                continue
            # E-to-dequeue includes network, local buffering and clock skew.
            lag = received_ns / 1e6 - event["E"]
            stats = delays.setdefault(sym, dict(first_receive_ns=received_ns,
                min_ms=lag, max_ms=lag, sum_ms=0.0))
            stats["last_receive_ns"] = received_ns
            stats["min_ms"] = min(stats["min_ms"], lag)
            stats["max_ms"] = max(stats["max_ms"], lag)
            stats["sum_ms"] += lag
            previous[sym] = seq, t, mid
            count[sym] += 1
            if not old or mid == old[2]:
                continue
            if sym == "ETHUSDT":
                local = previous.get("ETHUSDC")
                if pending is None and local and t > local[1]:
                    pending = t, mid > old[2], received_ns
            elif pending is not None:
                # Do not keep replacing the signal until the target changes.
                # A simultaneous or already-executed target is unorderable.
                if t > pending[0]:
                    trials += 1
                    hit = (mid > old[2]) == pending[1]
                    hits += int(hit)
                    arrival = pending[2] / 1e6 + arrival_ms
                    if t > arrival + clock_error_ms:
                        post += 1
                        post_hits += int(hit)
                        signed_bps += (1 if pending[1] else -1) * (mid / old[2] - 1) * 1e4
                    elif t + 1 <= arrival - clock_error_ms:
                        early += 1
                    else:
                        ambiguous += 1
                else:
                    censored += 1
                pending = None
    for sym, stats in delays.items():
        stats["mean_ms"] = stats.pop("sum_ms") / count[sym]
    print(json.dumps(dict(messages=count, resolved=trials, same_direction=hits,
        event_to_receive=delays, assumed_receive_to_order_ms=arrival_ms,
        clock_error_ms=clock_error_ms, before_arrival=early, ambiguous=ambiguous,
        post_arrival=post, post_arrival_hits=post_hits,
        signed_bps_per_resolved_signal=signed_bps / trials if trials else None,
        censored=censored + int(pending is not None)), sort_keys=True))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seconds", type=float)
    parser.add_argument("--arrival-ms", type=float, required=True,
                        help="Measured signal receipt to venue arrival, including decision time")
    parser.add_argument("--clock-error-ms", type=float, required=True,
                        help="Bound on local versus exchange clock error")
    args = parser.parse_args()
    if not (0 < args.seconds < math.inf and 0 <= args.arrival_ms < math.inf
            and 0 <= args.clock_error_ms < math.inf):
        parser.error("Expected finite positive duration and nonnegative delays")
    asyncio.run(measure(args.seconds, args.arrival_ms, args.clock_error_ms))
