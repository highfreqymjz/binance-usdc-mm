#!/usr/bin/env python3
"""Write a public-only shadow config.json from the venue's own contract rules.

usage: mm-mkconfig.py --venue {kraken,binance} --symbol SYMBOL --instruments FILE
                      --example examples/<venue>-shadow.json --out DIR [--replace]

FILE is what `exchange-connectors --venue V --environment live --symbol S query
instruments` printed (the {"status","payload",...} envelope) or the bare REST body:
Kraken /derivatives/api/v3/instruments, Binance /fapi/v1/exchangeInfo.

Units (price_decimals, quantity_decimals, tick, lot) and limits are derived
exactly from the venue's rules, the same way the service checks them
(crates/exchange-connectors/src/instrument.rs, crates/binance-protocol/src/metadata.rs):
  Kraken   tickSize -> price grid; contractValueTradePrecision -> quantity
           decimals (lot 1); maxPositionSize -> max_quantity; contractSize -> multiplier.
  Both     money_decimals is raised to price + quantity decimals when the example's
           is smaller (the service refuses a scale that cannot represent price x
           quantity exactly); initial_cash is rescaled to the same amount.
  Binance  PRICE_FILTER / LOT_SIZE / MIN_NOTIONAL (MARKET_LOT_SIZE stepSize must
           equal LOT_SIZE's); PERCENT_PRICE -> price_band (removed when the symbol
           lists none; Kraken contracts never carry one); rateLimits -> capacities
           of the x-mbx-* budget dimensions.
Refused: the contract is absent, listed twice, not trading, or a value is not an
exact decimal on the grid. Refused as well, before and after: anything that is not a
public shadow (private, execution, control_socket, model_release, fee_schedule, or any
order capability). WAL, stop file, runlog and alerts paths are placed under DIR.
Standard library only; reads files, never the network.
"""
import argparse
import decimal
import hashlib
import json
import os
import sys
from fractions import Fraction

D = decimal.Decimal
I64 = 2 ** 63 - 1


class Refused(Exception):
    pass


def load(path):
    raw = open(path, "rb").read()
    # Numbers as exact decimals: never through binary floating point.
    return raw, json.loads(raw, parse_float=D, parse_int=int)


def decimals_of(value, what):
    """Exact decimal and its number of fraction digits (trailing zeros removed)."""
    if isinstance(value, bool) or not isinstance(value, (int, D, str)):
        raise Refused("%s is not a number: %r" % (what, value))
    try:
        d = D(value) if not isinstance(value, D) else value
    except decimal.InvalidOperation:
        raise Refused("%s is not a decimal: %r" % (what, value))
    if not d.is_finite():
        raise Refused("%s is not finite" % what)
    d = d.normalize()
    places = max(0, -d.as_tuple().exponent)
    if places > 18:
        raise Refused("%s has %d decimals, more than 18" % (what, places))
    return d, places


def atoms(value, scale, what, wide=False):
    d, _ = decimals_of(value, what)
    scaled = d.scaleb(scale)
    if scaled != scaled.to_integral_value():
        raise Refused("%s = %s is not on the grid of %d decimals" % (what, value, scale))
    n = int(scaled)
    if not wide and abs(n) > I64:
        raise Refused("%s does not fit in 64 bits" % what)
    return n


def binance_decimal(text, what):
    """Mirror of binance_protocol::metadata::scale: digits and one dot only."""
    if not isinstance(text, str) or not text or text.count(".") > 1 or any(c not in "0123456789." for c in text):
        raise Refused("%s is not a plain decimal string: %r" % (what, text))
    frac = text.rstrip("0").split(".")[1] if "." in text.rstrip("0") else ""
    if len(frac) > 18:
        raise Refused("%s has %d decimals, more than 18" % (what, len(frac)))
    return len(frac)


def check_rules(r):
    u = r["units"]
    if (u["tick"] <= 0 or u["lot"] <= 0 or r["min_price"] < 0 or r["max_price"] < 0
            or (r["max_price"] != 0 and r["min_price"] > r["max_price"])
            or r["min_quantity"] <= 0 or r["max_quantity"] < r["min_quantity"]
            or r["min_notional_product_atoms"] < 0):
        raise Refused("derived values are not valid LIMIT rules: %s" % json.dumps(r))


def unwrap(body, venue):
    """Accept the `query instruments` envelope or the bare REST body."""
    if isinstance(body, dict) and "payload" in body and "status" in body:
        if body["status"] != 200:
            raise Refused("the saved query has HTTP status %s, not 200" % body["status"])
        if body.get("venue") not in (None, venue):
            raise Refused("the saved query is for venue %s, not %s" % (body.get("venue"), venue))
        if body.get("environment") not in (None, "live"):
            raise Refused("the saved query is for environment %s, not live" % body.get("environment"))
        return body["payload"]
    return body


def one(items, symbol, key):
    found = [i for i in items if isinstance(i, dict) and i.get(key) == symbol]
    if not found:
        raise Refused("%s is not listed in the instruments file" % symbol)
    if len(found) > 1:
        raise Refused("%s is listed more than once" % symbol)
    return found[0]


def kraken(body, symbol):
    i = one(body.get("instruments") or [], symbol, "symbol")
    # Mirror of execution::Binding::validate: only PF_ perpetuals (dated FF_
    # futures are listed as flexible_futures too).
    if not symbol.startswith("PF_") or i.get("lastTradingTime") is not None:
        raise Refused("%s is not a Kraken PF_ linear perpetual" % symbol)
    if (i.get("tradeable") is not True or i.get("type") != "flexible_futures"
            or i.get("isExpired") is True or i.get("suspended") is True):
        raise Refused("%s is not trading as a Kraken linear perpetual (tradeable=%s type=%s suspended=%s isExpired=%s)"
                      % (symbol, i.get("tradeable"), i.get("type"), i.get("suspended"), i.get("isExpired")))
    tick, pd = decimals_of(i.get("tickSize"), "tickSize")
    if tick <= 0:
        raise Refused("tickSize must be positive")
    precision = i.get("contractValueTradePrecision")
    if isinstance(precision, bool) or not isinstance(precision, int) or not 0 <= precision <= 18:
        raise Refused("contractValueTradePrecision %r is not a whole number of decimals in 0..18" % (precision,))
    qd = precision
    max_q = i.get("maxPositionSize")
    max_q_d, _ = decimals_of(max_q, "maxPositionSize")
    scaled = max_q_d.scaleb(qd)
    if scaled != scaled.to_integral_value():
        raise Refused("maxPositionSize %s is not a whole number of %d-decimal lots" % (max_q, qd))
    size, _ = decimals_of(i.get("contractSize"), "contractSize")
    if size <= 0:
        raise Refused("contractSize must be positive")
    multiplier = Fraction(size)
    rules = {
        "symbol": symbol,
        "units": {"price_decimals": pd, "quantity_decimals": qd, "tick": atoms(tick, pd, "tickSize"), "lot": 1},
        "min_price": atoms(tick, pd, "tickSize"),
        "max_price": 0,
        "min_quantity": 1,
        "max_quantity": atoms(max_q_d, qd, "maxPositionSize"),
        "min_notional_product_atoms": 0,
    }
    return rules, (multiplier.numerator, multiplier.denominator), None, None


def binance(body, symbol):
    s = one(body.get("symbols") or [], symbol, "symbol")
    if s.get("contractType") != "PERPETUAL":
        raise Refused("%s contractType is %s, not PERPETUAL" % (symbol, s.get("contractType")))
    if s.get("status") != "TRADING":
        raise Refused("%s status is %s, not TRADING" % (symbol, s.get("status")))
    if s.get("quoteAsset") != "USDC" or s.get("marginAsset") != "USDC":
        raise Refused("%s is not a USDC-margined USDC contract" % symbol)
    if s.get("underlyingType") not in (None, "COIN"):
        raise Refused("%s underlyingType %s is not COIN" % (symbol, s.get("underlyingType")))
    filters = s.get("filters") or []

    def get(name, required=True):
        found = [f for f in filters if f.get("filterType") == name]
        if len(found) > 1:
            raise Refused("%s filter %s is listed more than once" % (symbol, name))
        if not found and required:
            raise Refused("%s has no %s filter" % (symbol, name))
        return found[0] if found else None

    price, lot, notional, market = get("PRICE_FILTER"), get("LOT_SIZE"), get("MIN_NOTIONAL"), get("MARKET_LOT_SIZE", False)
    pd = binance_decimal(price.get("tickSize"), "tickSize")
    qd = binance_decimal(lot.get("stepSize"), "stepSize")
    for f, keys in ((price, ("minPrice", "maxPrice")), (lot, ("minQty", "maxQty")), (notional, ("notional",))):
        for k in keys:
            binance_decimal(f.get(k), k)
    if pd + qd > 18:
        raise Refused("price and quantity decimals together exceed 18")
    rules = {
        "symbol": symbol,
        "units": {"price_decimals": pd, "quantity_decimals": qd,
                  "tick": atoms(price["tickSize"], pd, "tickSize"), "lot": atoms(lot["stepSize"], qd, "stepSize")},
        "min_price": atoms(price["minPrice"], pd, "minPrice"),
        "max_price": atoms(price["maxPrice"], pd, "maxPrice"),
        "min_quantity": atoms(lot["minQty"], qd, "minQty"),
        "max_quantity": atoms(lot["maxQty"], qd, "maxQty"),
        "min_notional_product_atoms": atoms(notional["notional"], pd + qd, "MIN_NOTIONAL", wide=True),
    }
    if market is not None:
        binance_decimal(market.get("stepSize"), "MARKET_LOT_SIZE stepSize")
        if D(market["stepSize"]) != D(lot["stepSize"]):
            raise Refused("MARKET_LOT_SIZE stepSize %s differs from LOT_SIZE stepSize %s" % (market["stepSize"], lot["stepSize"]))
    band = get("PERCENT_PRICE", False)
    if band is not None:
        band = percent_price(band)
    capacities = {}
    for r in body.get("rateLimits") or []:
        unit = {"SECOND": "s", "MINUTE": "m"}.get(r.get("interval"))
        kind = {"REQUEST_WEIGHT": "x-mbx-used-weight-", "ORDERS": "x-mbx-order-count-"}.get(r.get("rateLimitType"))
        if unit and kind and isinstance(r.get("intervalNum"), int) and isinstance(r.get("limit"), int):
            capacities["%s%d%s" % (kind, r["intervalNum"], unit)] = r["limit"]
    return rules, (1, 1), capacities, band


def percent_price(f):
    """Mirror of binance_protocol::metadata::percent_price: the multipliers as
    exact integers at multiplierDecimal, never rounded."""
    n = f.get("multiplierDecimal")
    if isinstance(n, str) and n.isdigit():
        n = int(n)
    if isinstance(n, bool) or not isinstance(n, int) or not 0 <= n <= 18:
        raise Refused("PERCENT_PRICE multiplierDecimal %r is not a whole number in 0..18" % (n,))
    band = {}
    for key, out in (("multiplierUp", "multiplier_up"), ("multiplierDown", "multiplier_down")):
        if binance_decimal(f.get(key), "PERCENT_PRICE " + key) > n:
            raise Refused("PERCENT_PRICE %s %s is finer than multiplierDecimal %d" % (key, f.get(key), n))
        band[out] = atoms(f[key], n, "PERCENT_PRICE " + key)
    one = 10 ** n
    if not 0 < band["multiplier_down"] <= one <= band["multiplier_up"]:
        raise Refused("PERCENT_PRICE multipliers %s / %s do not bracket 1" % (f.get("multiplierDown"), f.get("multiplierUp")))
    band["multiplier_decimals"] = n
    return band


def public_only(c, where):
    problems = []
    # The private read-only example (examples/binance-private-readonly.json):
    # the private stream, no order capability; the service refuses read_only
    # with execution, a control socket or the decision shadow.
    read_only = c.get("read_only") is True
    if read_only:
        if c.get("private") is not True or c.get("decision_shadow"):
            problems.append("read_only needs private true and no decision_shadow")
    elif c.get("private") is not False:
        problems.append("private is not false")
    for key in ("execution", "control_socket", "model_release"):
        if c.get(key) is not None:
            problems.append("%s is set" % key)
    for name in ("binding", "core"):
        contract = (c.get(name) or {}).get("contract") or {}
        caps = contract.get("capabilities") or {}
        if any(v is not False for v in caps.values()) or not caps:
            problems.append("%s.contract.capabilities are not all false" % name)
        if contract.get("fee_schedule") is not None:
            problems.append("%s.contract.fee_schedule is set" % name)
    if problems:
        raise Refused("%s is not a public read-only shadow config: %s" % (where, "; ".join(problems)))


def experiment_only(c, where):
    # The restricted experiment (examples/binance-experiment.json): the
    # kernel's core.experiment rule with a real execution; the service
    # refuses it with a model release, the decision shadow, no private stream
    # or an emergency-only execution.
    problems = []
    execution = c.get("execution") or {}
    if c.get("private") is not True or c.get("read_only"):
        problems.append("private is not true or read_only is set")
    if not execution or execution.get("emergency_only", False) is not False:
        problems.append("execution is missing or emergency_only")
    for key in ("control_socket", "model_release", "model_release_file"):
        if c.get(key) is not None:
            problems.append("%s is set" % key)
    if c.get("decision_shadow"):
        problems.append("decision_shadow is set")
    if not (c.get("core") or {}).get("experiment"):
        problems.append("core.experiment is missing")
    if problems:
        raise Refused("%s is not a restricted experiment config: %s" % (where, "; ".join(problems)))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--venue", required=True, choices=["kraken", "binance"])
    ap.add_argument("--symbol", required=True)
    ap.add_argument("--instruments", required=True)
    ap.add_argument("--example", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--replace", action="store_true", help="overwrite an existing DIR/config.json")
    a = ap.parse_args(argv)
    try:
        raw, body = load(a.instruments)
        body = unwrap(body, a.venue)
        with open(a.example) as f:
            example = json.load(f)
        experiment = bool((example.get("core") or {}).get("experiment"))
        check = experiment_only if experiment else public_only
        check(example, a.example)
        if example.get("binding", {}).get("venue") != a.venue:
            raise Refused("the example is for venue %s, not %s" % (example.get("binding", {}).get("venue"), a.venue))
        rules, (num, den), capacities, band = (kraken if a.venue == "kraken" else binance)(body, a.symbol)
        check_rules(rules)
        out = os.path.abspath(a.out)
        target = os.path.join(out, "config.json")
        if os.path.exists(target) and not a.replace:
            raise Refused("%s exists; pass --replace to overwrite it (the WALs beside it are bound to the old config)" % target)
        c = example
        digest = hashlib.sha256(raw).hexdigest()
        # The service needs money_decimals >= price + quantity decimals, or it
        # cannot represent price x quantity exactly and refuses the contract.
        # Raise the example's scale to fit; initial_cash is in money atoms, so
        # it is rescaled to the same amount.
        product = rules["units"]["price_decimals"] + rules["units"]["quantity_decimals"]
        base = c["core"]["contract"]["money_decimals"]
        if c["binding"]["contract"]["money_decimals"] != base:
            raise Refused("the example's binding and core money_decimals differ")
        money = max(base, product)
        if money > 18:
            raise Refused("price and quantity decimals together (%d) exceed the 18 money decimals the service supports" % product)
        c["core"]["initial_cash"] = c["core"]["initial_cash"] * 10 ** (money - base)
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            contract["identity"]["instrument"] = a.symbol
            version = contract["limits"].get("version", contract["identity"].get("rules_version", 1))
            contract["limits"] = dict(rules, version=version)
            contract["multiplier_numerator"], contract["multiplier_denominator"] = num, den
            contract["money_decimals"] = money
            if band is None:
                contract.pop("price_band", None)
            else:
                contract["price_band"] = dict(band)
            if contract.get("fee_schedule") is not None:
                contract["fee_schedule"]["instrument"] = a.symbol
        c["core"]["mandate"]["provenance"] = "%s; limits from %s %s sha256 %s" % (
            "restricted-experiment" if experiment else "public-shadow-observation-only",
            a.venue, os.path.basename(a.instruments), digest)
        notes = []
        if capacities is not None:
            limits = c["core"]["requests"]["budget"]["limits"]
            for name, limit in limits.items():
                if name in capacities:
                    limit["capacity"] = capacities[name]
                elif name.startswith("x-mbx-"):
                    notes.append("%s: no matching rateLimits entry; capacity %d kept from the example" % (name, limit["capacity"]))
        c["core_wal"] = os.path.join(out, "core.wal")
        c["evidence_wal"] = os.path.join(out, "evidence.wal")
        c["stop_file"] = os.path.join(out, "stop")
        if c.get("runlog") is not None:
            c["runlog"]["directory"] = os.path.join(out, "runlog")
        if c.get("alerts") is not None:
            c["alerts"]["file"] = os.path.join(out, "alerts.jsonl")
        if experiment:
            c["execution"]["authority"] = os.path.join(out, "authority")
        check(c, "the generated config")
        os.makedirs(out, mode=0o750, exist_ok=True)
        tmp = target + ".tmp"
        with open(tmp, "w") as f:
            json.dump(c, f, indent=1)
            f.write("\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, target)
    except Refused as e:
        print("mm-mkconfig: refused: %s" % e, file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError, TypeError) as e:
        print("mm-mkconfig: error: %s: %s" % (type(e).__name__, e), file=sys.stderr)
        return 1
    for n in notes:
        print("mm-mkconfig: note: %s" % n, file=sys.stderr)
    print(json.dumps({"config": target, "venue": a.venue, "symbol": a.symbol, "limits": rules,
                      "multiplier": [num, den], "instruments_sha256": digest}, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
