"""Forward-only paired bookTicker diagnostic. No credentials, order API or stored tape."""
import asyncio
import json
import math
import sys
import websockets


async def measure(seconds):
    endpoint = "wss://fstream.binance.com/public/stream?streams=solusdt@bookTicker/solusdc@bookTicker"
    previous = {}
    count = {"SOLUSDT": 0, "SOLUSDC": 0}
    pending = None
    trials = hits = censored = 0
    async with websockets.connect(endpoint, max_queue=4, open_timeout=10) as ws:
        stop = asyncio.get_running_loop().time() + seconds
        while (left := stop - asyncio.get_running_loop().time()) > 0:
            try:
                event = json.loads(await asyncio.wait_for(ws.recv(), left))["data"]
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
            previous[sym] = seq, t, mid
            count[sym] += 1
            if not old or mid == old[2]:
                continue
            if sym == "SOLUSDT":
                local = previous.get("SOLUSDC")
                if pending is None and local and t > local[1]:
                    pending = t, mid > old[2]
            elif pending is not None:
                # Do not keep replacing the signal until the target changes.
                # A simultaneous or already-executed target is unorderable.
                if t > pending[0]:
                    trials += 1
                    hits += int((mid > old[2]) == pending[1])
                else:
                    censored += 1
                pending = None
    print(json.dumps(dict(messages=count, resolved=trials, same_direction=hits,
                          censored=censored + int(pending is not None)), sort_keys=True))


if __name__ == "__main__":
    asyncio.run(measure(float(sys.argv[1])))
