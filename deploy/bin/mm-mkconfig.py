#!/usr/bin/env python3
"""Provision public Shadow or an independently authorized Live execution instance.

usage: mm-mkconfig.py --venue binance --symbol SYMBOL [--bin PATH]
                      --out DIR (--policy PATH | --live-policy PATH | --replace)
                      --server-uncertainty-ms N
                      --exclusive-request-scopes

The runtime fetches public exchangeInfo using the instance network guard.

Units (price_decimals, quantity_decimals, tick, lot) and limits are derived
exactly from Binance rules, the same way the service checks them
(crates/exchange-connectors/src/instrument.rs, crates/exchange-connectors/src/adapter.rs):
  money_decimals is raised to price + quantity decimals when the instance's
           is smaller (the service refuses a scale that cannot represent price x
           quantity exactly).
  Binance  PRICE_FILTER / LOT_SIZE / MIN_NOTIONAL (MARKET_LOT_SIZE stepSize must
           equal LOT_SIZE's); PERCENT_PRICE -> price_band (removed when the symbol
           lists none); rateLimits -> capacities
           of the x-mbx-* budget dimensions.
Refused: the contract is absent, listed twice, not trading, or a value is not an
exact decimal on the grid. Shadow provisioning refuses private transport and execution capabilities. WAL, stop file, runlog and alerts paths are placed under DIR.
The public generator leaves account fee_schedule null. Account-specific rates require an authenticated observation.
The public Shadow mandate can carry the operating authorization (profit-rate
floor, resource rates, multiplier steps, review horizon, ρ_max) the control
Learner solves under. Quote sides, gross exposure and exit authorization must be
explicitly null. First install creates the public learning and lifecycle
contracts and a finite evaluation horizon with no send authority.
Monetary values must be explicit in the template.
The installed runtime performs the public API read.
Rule freshness is local. Runtime official reads fetch and validate current rules.
"""
import argparse
import decimal
import math
import re
import subprocess
import json
import os
import sys
import tempfile
import time

D = decimal.Decimal
I64 = 2 ** 63 - 1
U64 = 2 ** 64 - 1


class Refused(Exception):
    pass


def read_evidence(binary, venue, symbol, directory, query, path, private=False, extra=(), symbol_scoped=True):
    result = subprocess.run([binary, "--venue", venue, "--environment", "live",
                             "--symbol", symbol, "query", query, "--state-dir", directory, *extra],
                            stdout=subprocess.PIPE, check=False)
    if result.returncode:
        raise Refused(f"{query} query exited with status {result.returncode}")
    evidence = json.loads(result.stdout)
    source = evidence.get("source") if isinstance(evidence, dict) else None
    if (not isinstance(source, dict) or evidence.get("schema") != "mm-query-evidence-v1"
            or evidence.get("status") != 200 or evidence.get("accepted") is not True
            or evidence.get("venue") != venue or evidence.get("environment") != "live"
            or evidence.get("symbol") != symbol or source.get("method") != "GET"
            or source.get("path") != path or source.get("authenticated") is not private
            or not re.fullmatch(r"[0-9a-f]{64}", str(source.get("body_sha256")))
            or (private and symbol_scoped and source.get("parameters", {}).get("symbol") != symbol)):
        raise Refused(f"{query} evidence differs from the requested read")
    return evidence


def read_instruments(binary, venue, symbol, directory):
    evidence = read_evidence(binary, venue, symbol, directory, "instruments", "/fapi/v1/exchangeInfo")
    return evidence["payload"], evidence["source"]["body_sha256"]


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


def one(items, symbol, key):
    found = [i for i in items if isinstance(i, dict) and i.get(key) == symbol]
    if not found:
        raise Refused("%s is not listed in the instruments file" % symbol)
    if len(found) > 1:
        raise Refused("%s is listed more than once" % symbol)
    return found[0]


def linear_assets(row):
    base, quote = row.get("baseAsset"), row.get("quoteAsset")
    if "contractSize" in row and decimals_of(row["contractSize"], "contractSize")[0] != 1:
        raise Refused("nonunit contractSize is unsupported")
    if not (isinstance(base, str) and base and quote in ("USDT", "USDC")
            and base != quote and row.get("marginAsset") == quote
            and row.get("symbol") == base + quote and row.get("contractType") == "PERPETUAL"
            and row.get("underlyingType") == "COIN" and row.get("status") == "TRADING"):
        raise Refused("unsupported linear perpetual: %s" % row.get("symbol"))
    return base, quote


def market_identity(body, symbol):
    rows = body["symbols"]
    base, quote = linear_assets(one(rows, symbol, "symbol"))
    references = []
    for row in rows:
        if not isinstance(row, dict) or row.get("baseAsset") != base or row.get("symbol") == symbol:
            continue
        try:
            rules, *_ = binance(body, row["symbol"])
            check_rules(rules)
        except (Refused, KeyError, TypeError):
            continue
        references.append({"symbol": row["symbol"], "units": rules["units"]})
    if len(references) > 1:
        raise Refused("ambiguous reference instrument")
    return {"settlement_currency": quote, "reference_market": next(iter(references), None)}


def binance(body, symbol):
    s = one(body.get("symbols") or [], symbol, "symbol")
    linear_assets(s)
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
    market_rules = None
    if market is not None:
        binance_decimal(market.get("stepSize"), "MARKET_LOT_SIZE stepSize")
        if D(market["stepSize"]) != D(lot["stepSize"]):
            raise Refused("MARKET_LOT_SIZE stepSize %s differs from LOT_SIZE stepSize %s" % (market["stepSize"], lot["stepSize"]))
        for key in ("minQty", "maxQty"):
            binance_decimal(market.get(key), "MARKET_LOT_SIZE " + key)
        market_rules = dict(rules, min_quantity=atoms(market["minQty"], qd, "market minQty"),
                            max_quantity=atoms(market["maxQty"], qd, "market maxQty"))
        check_rules(market_rules)
    band = get("PERCENT_PRICE", False)
    if band is not None:
        band = percent_price(band)
    return rules, (1, 1), rate_limits(body), band, market_rules


def rate_limits(body):
    """Strict mirror of the runtime's exchangeInfo limit parser."""
    rows = body.get("rateLimits")
    if not isinstance(rows, list) or not 0 < len(rows) <= 64:
        raise Refused("exchangeInfo rateLimits absent or excessive")
    limits = {}
    intervals = {"SECOND": ("s", 1_000), "MINUTE": ("m", 60_000),
                 "HOUR": ("h", 3_600_000), "DAY": ("d", 86_400_000)}
    kinds = {"REQUEST_WEIGHT": "x-mbx-used-weight-", "ORDERS": "x-mbx-order-count-"}
    for row in rows:
        if not isinstance(row, dict):
            raise Refused("rateLimits entry is not an object")
        kind, interval = kinds.get(row.get("rateLimitType")), intervals.get(row.get("interval"))
        if kind is None or interval is None:
            raise Refused("unsupported rateLimits type or interval: %r" % row)
        count, capacity = row.get("intervalNum"), row.get("limit")
        if any(isinstance(v, bool) or not isinstance(v, int) or not 0 < v <= U64
               for v in (count, capacity)):
            raise Refused("rateLimits intervalNum and limit must be positive u64 integers")
        unit, milliseconds = interval
        window_ms = count * milliseconds
        if window_ms > U64:
            raise Refused("rateLimits interval overflows milliseconds")
        dimension = "%s%d%s" % (kind, count, unit)
        if dimension in limits:
            raise Refused("duplicate rateLimits dimension: %s" % dimension)
        limits[dimension] = {"window_ms": window_ms, "capacity": capacity}
    if not any(k.startswith("x-mbx-used-weight-") for k in limits):
        raise Refused("exchangeInfo REQUEST_WEIGHT limit absent")
    return limits


def rebuild_request_limits(requests, live):
    """New empty request ledger; never retain stale venue dimensions."""
    budget = requests["budget"]
    if (budget.get("usage") or budget.get("reservations") or budget.get("ready")
            or budget.get("last_serial", 0) or budget.get("latest_server_lower_ms", 0)
            or budget.get("blocked_until_ms", 0) or budget.get("token_usage")):
        raise Refused("configuration template contains a live request ledger")
    if any(k.startswith("x-mbx-") for k in budget.get("token_buckets", {})):
        raise Refused("venue windows cannot retain template token-bucket overrides")
    old_limits = budget["limits"]
    for dimension, floor in budget.get("protected", {}).items():
        if dimension.startswith("x-mbx-") and dimension not in live:
            raise Refused("protected user floor refers to absent rate limit: %s" % dimension)
        if dimension in live and (isinstance(floor, bool) or not isinstance(floor, int)
                                  or not 0 <= floor <= live[dimension]["capacity"]):
            raise Refused("protected user floor exceeds current rate limit: %s" % dimension)
    budget["limits"] = {k: v for k, v in old_limits.items() if not k.startswith("x-mbx-")}
    budget["limits"].update(live)
    # Endpoint costs are protocol contracts; preserve stricter local floors
    # and apply each cost to every current window in the same sharing scope.
    protocol = {"cancel": (1, 0), "query": (1, 0), "deadman": (10, 0),
                "public_read": (20, 0), "listen_key": (1, 0),
                "place": (0, 1), "amend": (0, 1), "reduce": (0, 1)}
    command_costs = requests["command_costs"]
    for command in command_costs.keys() | protocol.keys():
        costs = command_costs.setdefault(command, {})
        weight, orders = protocol.get(command, (0, 0))
        for dimension, cost in costs.items():
            if isinstance(cost, bool) or not isinstance(cost, int) or not 0 <= cost <= U64:
                raise Refused("invalid request cost for %s/%s" % (command, dimension))
            if dimension.startswith("x-mbx-used-weight-"):
                weight = max(weight, cost)
            elif dimension.startswith("x-mbx-order-count-"):
                orders = max(orders, cost)
            elif dimension.startswith("x-mbx-"):
                raise Refused("unsupported request cost dimension: %s" % dimension)
        preserved = {k: v for k, v in costs.items() if not k.startswith("x-mbx-")}
        for dimension in live:
            cost = weight if dimension.startswith("x-mbx-used-weight-") else orders
            if cost:
                preserved[dimension] = cost
        command_costs[command] = preserved
    # exchangeInfo does not supply connection-scope windows. Require explicit
    # local throttles for traffic that cannot be budgeted from its response.
    for command in ("ws_connect", "ws_message"):
        costs = command_costs.get(command, {})
        if not any(cost > 0 and not key.startswith("x-mbx-") for key, cost in costs.items()):
            raise Refused(f"{command} requires a positive cost in a local throttle window")
        for key in costs:
            if key not in budget["limits"]:
                raise Refused(f"{command} names missing throttle window {key}")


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


MANDATE_VALUES = {
    "capital_authorization", "loss_reference_equity_product_atoms",
    "protected_product_atoms", "maximum_loss_product_atoms",
    "experiment_loss_product_atoms", "provenance",
}
MANDATE_OPTIONAL = {"max_absolute_quantity_atoms", "operating", "disposal_cutoff_ns"}
MANDATE_AUTHORIZATION = {
    "expires_ns", "quote_sides", "max_gross_quantity_atoms", "exit_policy",
}


def unapproved_shadow_mandate(value, evaluation_t=None):
    """No-send evaluation T is allowed only when bound to a lifecycle.

    All order-side, exposure and exit authorization fields remain null.
    A finite evaluation clock does not grant transport or risk permission.
    """
    if not isinstance(value, dict):
        raise Refused("Shadow mandate must be an object")
    fields = set(value)
    # A net quantity ceiling is an optional additional authorization. Leaving
    # it out lets the account's live margin and the venue's quantity rules
    # determine the feasible inventory domain.
    required = MANDATE_VALUES | MANDATE_AUTHORIZATION
    if not required <= fields <= required | MANDATE_OPTIONAL:
        raise Refused("Shadow mandate contains unknown fields or lacks required authorization fields")
    if any(value.get(key) is not None for key in MANDATE_AUTHORIZATION if key != "expires_ns"):
        raise Refused("public Shadow cannot copy or create order/exposure/exit authorization")
    if value.get("disposal_cutoff_ns") is not None:
        raise Refused("public Shadow cannot authorize a terminal disposal cutoff")
    if value["expires_ns"] != evaluation_t:
        raise Refused("public Shadow evaluation T must equal the lifecycle T (or be null without lifecycle)")
    if not isinstance(value["provenance"], str) or not value["provenance"].strip():
        raise Refused("Shadow mandate requires explicit provenance")
    integer_fields = (MANDATE_VALUES - {"provenance", "capital_authorization"}) | {"max_absolute_quantity_atoms"}
    for key in integer_fields & fields:
        if isinstance(value[key], bool) or not isinstance(value[key], int):
            raise Refused("Shadow mandate requires an explicit integer for " + key)
    operating = value.get("operating")
    if operating is not None:
        check_operating_authorization(operating)
    capital = value["capital_authorization"]
    protected = value["protected_product_atoms"]
    loss = value["maximum_loss_product_atoms"]
    reference = value["loss_reference_equity_product_atoms"]
    if not isinstance(capital, dict) or set(capital) not in (
            {"basis"}, {"basis", "limit_product_atoms"}):
        raise Refused("capital_authorization needs an explicit account_equity or dedicated_amount basis")
    basis = capital.get("basis")
    if basis == "account_equity":
        if set(capital) != {"basis"}:
            raise Refused("account_equity capital authorization has no fixed limit")
        capital_limit = None
    elif basis == "dedicated_amount":
        capital_limit = capital.get("limit_product_atoms")
        if type(capital_limit) is not int or capital_limit <= 0:
            raise Refused("dedicated_amount capital authorization needs a positive explicit limit")
    else:
        raise Refused("unknown capital authorization basis")
    if (protected < 0
            or (capital_limit is not None and (protected > capital_limit or loss > capital_limit - protected))
            or not 0 < loss
            or not 0 < reference < (1 << 127)
            or loss > reference - protected
            or ("max_absolute_quantity_atoms" in value and value["max_absolute_quantity_atoms"] <= 0)
            or not 0 <= value["experiment_loss_product_atoms"] <= loss):
        raise Refused("invalid explicit Shadow mandate bounds")
    return dict(value)


OPERATING_RATES = ("running_risk_rate_limit", "request_rate_limit", "capital_limit",
                   "evidence_window_seconds", "review_seconds",
                   "risk_multiplier_cap", "request_multiplier_cap",
                   "capital_multiplier_cap", "maximum_multiplier_step", "signal_noise_floor")
OPERATING_NONNEGATIVE = ("risk_multiplier_step", "request_multiplier_step",
                        "capital_multiplier_step", "initial_risk_multiplier")
OPERATING_FIELDS = set(OPERATING_RATES) | set(OPERATING_NONNEGATIVE) | {
    "minimum_profit_rate", "maximum_loss_touch_probability", "minimum_window_fills",
    "maximum_missed_windows",
}


def check_operating_authorization(value):
    """Mirror mm_core::risk::OperatingAuthorization::validate.

    Rates are per second of real elapsed time in the settlement currency's
    money units (not atoms): they are not rescaled with money_decimals.
    """
    optional = {"operating_stress"}
    if not isinstance(value, dict) or not OPERATING_FIELDS <= set(value) <= OPERATING_FIELDS | optional:
        raise Refused("core.mandate.operating must give " + ", ".join(sorted(OPERATING_FIELDS))
                      + " (optionally operating_stress)")

    def number(key):
        x = value[key]
        if isinstance(x, bool) or not isinstance(x, (int, float)) or x != x or x in (float("inf"), float("-inf")):
            raise Refused("operating.%s must be a finite number" % key)
        return x

    number("minimum_profit_rate")
    for key in OPERATING_RATES:
        if number(key) <= 0:
            raise Refused("operating.%s must be positive" % key)
    for key in OPERATING_NONNEGATIVE:
        if number(key) < 0:
            raise Refused("operating.%s must be nonnegative" % key)
    if not 0 <= number("maximum_loss_touch_probability") <= 1:
        raise Refused("operating.maximum_loss_touch_probability must be in [0, 1]")
    if value["initial_risk_multiplier"] > value["risk_multiplier_cap"]:
        raise Refused("operating risk/resource shadow prices must not exceed their caps")
    for key in ("minimum_window_fills", "maximum_missed_windows"):
        x = value[key]
        if isinstance(x, bool) or not isinstance(x, int) or x <= 0 or x > U64:
            raise Refused("operating.%s must be a positive integer" % key)
    return dict(value)


def initialize_public_learning(config, rules, learner, origin):
    """Generate a fresh learning policy from the instance and official rules."""
    tick = rules["units"]["tick"]
    lot = rules["units"]["lot"]
    first_tick = max(1, (rules["min_price"] + tick - 1) // tick)
    last_tick = (rules["max_price"] or I64) // tick
    maximum_lots = rules["max_quantity"] // lot
    core = config["core"]
    maximum_age = core.get("price_band_gate", {}).get("maximum_mark_age_ms", 3000) * 1_000_000
    config["model_lifecycle"] = {"learner_directory": learner}
    config["public_learning"] = {
        "directory": os.path.join(learner, "public"),
        "time_origin_ns": origin,
        "schema": {"version": "public-aggressor-lot-powers-of-two-v1",
                   "trade_lots": [2, 4, 8, 16, 32, 64, 128, 256]},
        "imbalance_levels": min(5, core["maximum_book_levels"]),
        "support": {
            "minimum_spread_ticks": 1,
            "maximum_spread_ticks": last_tick,
            "minimum_mark_ticks": first_tick,
            "maximum_mark_ticks": last_tick,
            "maximum_market_age_ns": maximum_age,
            "maximum_order_lots": maximum_lots,
            "maximum_inventory_lots": maximum_lots,
        },
        "maximum_market_age_ns": maximum_age,
        "window_receipts": 16384,
        "minimum_records": 8192,
        "scoring_records": 4096,
        "holdout_fraction": 0.25,
        "memory_residual_confidence": 0.99,
    }


def initialize_shadow_learning(config, rules, out):
    origin = time.time_ns()
    learner = os.path.join("/var/lib/mm-learner", os.path.basename(out))
    initialize_public_learning(config, rules, learner, origin)
    # A finite numerical evaluation window in this credential-free mode only.
    mandate = config["core"]["mandate"]
    mandate["expires_ns"] = origin + 86_400_000_000_000
    mandate["provenance"] += "; automatic 24h public Shadow evaluation; no send authority"


def public_only(c, where):
    lifecycle = c.get("model_lifecycle")
    mandate = (c.get("core") or {}).get("mandate") or {}
    evaluation_t = None
    if lifecycle is not None:
        if not isinstance(lifecycle, dict):
            raise Refused("model_lifecycle must be an object")
        evaluation_t = mandate.get("expires_ns")
        if isinstance(evaluation_t, bool) or not isinstance(evaluation_t, int) or evaluation_t <= 0:
            raise Refused("a public lifecycle requires a finite positive authorization end T in core.mandate.expires_ns")
    unapproved_shadow_mandate(mandate, evaluation_t)
    problems = []
    if c.get("private") is not False:
        problems.append("private is not false")
    for key in ("execution", "account_observation", "control_socket"):
        if c.get(key) is not None:
            problems.append("%s is set" % key)
    for name in ("binding", "core"):
        contract = (c.get(name) or {}).get("contract") or {}
        caps = contract.get("capabilities") or {}
        if any(v is not False for v in caps.values()) or not caps:
            problems.append("%s.contract.capabilities are not all false" % name)
    if problems:
        raise Refused("%s is not a public read-only shadow config: %s" % (where, "; ".join(problems)))


def check_learning_contract(lifecycle, public):
    """The two Learner workers run in one process on one evidence source."""
    if public is None and lifecycle is not None:
        raise Refused("model lifecycle requires a public learning policy: the control Learner consumes the committed market law")
    if public is None:
        return
    confidence = public.get("memory_residual_confidence")
    if (isinstance(confidence, bool) or not isinstance(confidence, (int, float))
            or not math.isfinite(confidence) or not 0 < confidence < 1):
        raise Refused("public learning requires memory_residual_confidence in (0, 1) for the stationary residual bound")
    if lifecycle is None:
        return
    if not lifecycle.get("learner_directory"):
        raise Refused("public learning with a model lifecycle requires learner_directory")
    if not os.path.isabs(public.get("directory", "")):
        raise Refused("public learning directory must be absolute")


def official_rules_policy(refresh_ms, valid_for_ms, timeout_ms):
    """Mirror OfficialRulesPolicy: explicit local maximum accepted age."""
    for name, value in (("rules-refresh-ms", refresh_ms),
                        ("rules-valid-for-ms", valid_for_ms),
                        ("timeout_ms", timeout_ms)):
        if isinstance(value, bool) or not isinstance(value, int) or not 0 < value <= U64:
            raise Refused("%s must be a positive u64 integer" % name)
    needed = refresh_ms + 4 * timeout_ms
    if refresh_ms < timeout_ms or needed > U64 or valid_for_ms <= needed:
        raise Refused("rules-refresh-ms must be at least timeout_ms and rules-valid-for-ms must exceed refresh + 4 * timeout_ms")
    if valid_for_ms > U64 // 1_000_000:
        raise Refused("rules-valid-for-ms overflows the nanosecond validity clock")
    return {"refresh_ms": refresh_ms, "valid_for_ms": valid_for_ms}


def public_request_policy(limits, transport_drain_ms, server_uncertainty_ms):
    for name, value in (("transport-drain-ms", transport_drain_ms),
                        ("server-uncertainty-ms", server_uncertainty_ms)):
        if isinstance(value, bool) or not isinstance(value, int) or not 0 < value <= U64:
            raise Refused("%s must be a positive u64 integer" % name)
    return {"bootstrap": {"exclusive_scopes": sorted(limits),
                          "transport_drain_ms": transport_drain_ms},
            "server_uncertainty_ms": server_uncertainty_ms}


def initial_config(policy, venue, symbol, rules, directory, identity):
    required = {"deployment", "account", "account_policy", "exit_reserve_numerator",
                "exit_reserve_denominator", "money_decimals", "core", "runtime"}
    if not isinstance(policy, dict) or set(policy) != required:
        raise Refused("first-install policy requires exactly " + ", ".join(sorted(required)))
    core = policy["core"]
    if not isinstance(core, dict) or "contract" in core:
        raise Refused("first-install core policy cannot supply a contract")
    runtime = policy["runtime"]
    allowed = {"timeout_ms", "maximum_record_bytes", "reconnects", "ping_interval_ms",
               "silence_timeout_ms", "queue_capacity", "maximum_batch_records",
               "maximum_core_wal_bytes", "storage_budget",
               "core_wal_segment_bytes", "runlog", "alerts",
               "core_wal_checkpoint", "wal_group_commit"}
    if not isinstance(runtime, dict) or runtime.keys() - allowed:
        raise Refused("unexpected first-install runtime settings")
    caps = dict.fromkeys(("post_only", "cancel", "amend_loses_priority", "reduce_only_limit",
                          "reduce_only_market"), False)
    contract = {key: policy[key] for key in ("money_decimals", "account_policy",
                "exit_reserve_numerator", "exit_reserve_denominator")}
    contract.update(identity={"venue": venue, "instrument": symbol, "account": policy["account"],
                              **identity, "rules_version": 1,
                              "model_version": 1, "mandate_version": 1},
                    capabilities=caps, maintenance=[], fee_schedule=None, limits=dict(rules, version=1))
    return dict(runtime, private=False, binding={"venue": venue, "environment": "live",
                "deployment": policy["deployment"], "contract": dict(contract)},
                core=dict(core, contract=dict(contract)), status_socket=os.path.join(directory, "status.sock"))


def publish_config(directory, config, replace, binary, venue, symbol, execution=False):
    target = os.path.join(directory, "config.json")
    with tempfile.NamedTemporaryFile(mode="w", dir=directory, prefix=".config-", delete=False) as output:
        temp_path = output.name
        try:
            json.dump(config, output, indent=1)
            output.write("\n")
            output.flush()
            # The credential-free Learner reads the instance config via group mm.
            os.fchmod(output.fileno(), 0o640)
            os.fsync(output.fileno())
            command = ["validate-execution", "--config", temp_path] if execution else [
                "shadow", "--config", temp_path, "--validate-only"]
            check = subprocess.run([binary, "--venue", venue, "--environment", "live",
                                    "--symbol", symbol, *command], stdout=subprocess.PIPE)
            if check.returncode:
                raise Refused("runtime rejected the generated configuration")
            if replace:
                os.replace(temp_path, target)
            else:
                try:
                    os.link(temp_path, target)
                except FileExistsError as error:
                    raise Refused(f"{target} exists; use --replace after verifying state compatibility") from error
        finally:
            if os.path.lexists(temp_path):
                os.unlink(temp_path)
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def live_initial_config(policy, args, rules, multiplier, band, market_rules, directory, identity):
    required = {"deployment", "account", "account_policy", "account_product_access_confirmed", "money_decimals",
                "quantity_decimals", "exit_reserve_numerator", "exit_reserve_denominator",
                "capabilities", "mandate", "account_inception_ms", "fee_rounding_scale"}
    if not isinstance(policy, dict) or set(policy) != required:
        raise Refused("Live policy requires " + ", ".join(sorted(required)))
    if policy["account_product_access_confirmed"] is not True:
        raise Refused("account product eligibility must be confirmed")
    mandate = policy["mandate"]
    if not (mandate.get("operating") or mandate.get("identification")):
        raise Refused("missing Live risk mandate")
    end = mandate.get("expires_ns")
    cutoff = mandate.get("disposal_cutoff_ns")
    if type(end) is not int or type(cutoff) is not int or not time.time_ns() < end <= cutoff <= U64:
        raise Refused("Live policy requires reviewed operating and disposal deadlines")
    units = rules["units"]
    money = policy["money_decimals"]
    if (type(money) is not int
            or not units["price_decimals"] + units["quantity_decimals"] <= money <= 18
            or type(policy["quantity_decimals"]) is not int
            or policy["quantity_decimals"] != units["quantity_decimals"]):
        raise Refused("Live mandate and maintenance must use reviewed money and quantity atom scales")
    inception = policy["account_inception_ms"]
    if type(inception) is not int or not 0 < inception < time.time_ns() // 1_000_000:
        raise Refused("Live account inception must be an explicit earlier exchange time in milliseconds")

    read = (args.bin, args.venue, args.symbol, directory)
    account = read_evidence(*read, "account-config", "/fapi/v1/accountConfig", True, symbol_scoped=False)["payload"]
    if account.get("canTrade") is not True or account.get("multiAssetsMargin") is not False or account.get("dualSidePosition") is not False:
        raise Refused("Live requires a trade-enabled single-asset one-way account")
    rows = read_evidence(*read, "symbol-config", "/fapi/v1/symbolConfig", True)["payload"]
    observed = one(rows, args.symbol, "symbol")
    auto_add = observed.get("isAutoAddMargin")
    if observed.get("marginType") != "ISOLATED" or not (auto_add is False or auto_add == "false"):
        raise Refused("Live requires isolated margin with automatic margin addition disabled")
    if type(observed.get("leverage")) is not int or observed["leverage"] <= 0:
        raise Refused("account leverage missing")
    observed_policy = {"leverage": observed["leverage"], "margin_mode": "isolated",
                       "position_mode": "one_way", "auto_add_margin": False}
    if observed_policy != policy["account_policy"]:
        raise Refused("actual account settings differ from the authorized leverage or margin policy")
    commission = read_evidence(*read, "commission", "/fapi/v1/commissionRate", True)
    tiers = read_evidence(*read, "leverage-bracket", "/fapi/v1/leverageBracket", True,
                          ("--money-decimals", str(money)))["normalized"]
    if tiers.get("money_decimals") != money or not tiers.get("maintenance"):
        raise Refused("missing account maintenance brackets in the authorized settlement scale")
    contract = {key: policy[key] for key in ("money_decimals", "account_policy",
                                            "exit_reserve_numerator", "exit_reserve_denominator", "capabilities")}
    contract.update(
        identity={"venue": args.venue, "instrument": args.symbol, "account": policy["account"],
                  **identity, "rules_version": 1, "model_version": 1, "mandate_version": 1},
        limits=dict(rules, version=1),
        market_limits=dict(market_rules, version=1) if market_rules is not None else None,
        multiplier_numerator=multiplier[0], multiplier_denominator=multiplier[1],
        maintenance=tiers["maintenance"],
        fee_schedule=dict(commission["normalized"], venue=args.venue, instrument=args.symbol, account=policy["account"],
                          fee_currency=identity["settlement_currency"], rounding_scale=policy["fee_rounding_scale"],
                          effective_ms=commission["source"]["received_at_ms"], expires_ms=None, version=1,
                          source="commissionRate:" + commission["source"]["body_sha256"], eligible=True),
    )
    if band is not None:
        contract["price_band"] = band
    # Local defaults for one instrument. The runtime checks request
    # loads against the observed venue windows and refuses incompatible timing.
    timeout = 300
    configured_requests = {
        "budget": {
            "version": 1, "limits": {"ws-connect-local": {"window_ms": 60_000, "capacity": 30},
                                     "ws-message-local": {"window_ms": 1_000, "capacity": 32}},
            "token_buckets": {}, "token_states": {}, "last_serial": 0, "protected": {},
            "usage": {}, "reservations": {}, "latest_server_lower_ms": 0, "blocked_until_ms": 0,
            "throttle": {}, "throttle_streak": 0,
            # Every venue request and WebSocket message holds a reservation
            # until all its accounting windows end: one-minute REST/connect
            # windows and ~12 pings/s on three links exceed 128 at start-up.
            "maximum_reservations": 4096, "maximum_windows": 8,
        },
        "command_costs": {"ws_connect": {"ws-connect-local": 1}, "ws_message": {"ws-message-local": 1}},
    }
    return {
        "private": True, "timeout_ms": timeout, "ping_interval_ms": 250, "silence_timeout_ms": 1_500,
        "reconnects": 8, "maximum_record_bytes": 32 << 20, "core_wal_segment_bytes": 128 << 20,
        "binding": {"venue": args.venue, "environment": "live", "deployment": policy["deployment"],
                    "contract": contract},
        "core": {"contract": contract, "mandate": mandate, "maximum_orders": 8,
                 "maximum_commands": 32, "maximum_book_levels": 4_096,
                 "maximum_frame_facts": 8_192, "maximum_sources": 64, "requests": configured_requests,
                 "safety_policy": {"provenance": "live-first-install", "health_ttl_ms": 5_000,
                                   "countdown_ms": 30_000, "delivery_budget_ms": 1_000}},
        "execution": {"owner": "live-" + os.path.basename(directory), "clock_epoch": policy["deployment"],
                      "lease_ms": 6_000, "maximum_admission_ms": 350,
                      "recovery": {"inception_ms": inception, "retained_since_ms": inception,
                                   "maximum_pages": 32, "refresh_ms": 1_500, "health_ttl_ms": 5_000,
                                   "maximum_cycle_ms": 1_200, "light": {"full_refresh_ms": 120_000,
                                       "full_spacing_ms": 60_000, "full_valid_ms": 900_000,
                                       "commission_refresh_ms": 300_000}}},
    }


def prepare_live(args, directory):
    learner = os.path.join("/var/lib/mm-learner", os.path.basename(directory))
    if os.listdir(directory) or (os.path.exists(learner) and os.listdir(learner)):
        raise Refused("Live initialization requires fresh Trader and Learner directories")
    if any(os.path.realpath(path) != path for path in (directory, learner)) or os.path.commonpath([directory, learner]) in (directory, learner):
        raise Refused("Live Trader and Learner directories must be disjoint and unaliased")
    with open(args.live_policy) as source:
        policy = json.load(source)
    body, digest = read_instruments(args.bin, args.venue, args.symbol, directory)
    rules, multiplier, limits, band, market = binance(body, args.symbol)
    check_rules(rules)
    config = live_initial_config(policy, args, rules, multiplier, band, market, directory, market_identity(body, args.symbol))
    rebuild_request_limits(config["core"]["requests"], limits)
    config["execution"].update(public_request_policy(config["core"]["requests"]["budget"]["limits"],
                                                      config["timeout_ms"], args.server_uncertainty_ms))
    initialize_public_learning(config, rules, learner, time.time_ns())
    check_learning_contract(config["model_lifecycle"], config["public_learning"])
    timeout = config["timeout_ms"]
    # exchangeInfo is the whole venue (about 1.2 MB) and every read is a
    # durable Trader evidence record; filters change rarely and by notice.
    refresh = max(900_000, timeout)
    if config.get("official_rules") is None:
        config["official_rules"] = official_rules_policy(refresh, refresh + 8 * timeout, timeout)
    for field, filename in (("core_wal", "core.wal"), ("stop_file", "stop"),
                            ("status_socket", "status.sock"), ("control_socket", "control.sock")):
        config[field] = os.path.join(directory, filename)
    config["execution"]["authority"] = os.path.join(directory, "authority.json")
    config["runlog"] = dict(config.get("runlog") or {}, directory=os.path.join(directory, "runlog"))
    if config.get("storage_budget") is not None:
        config["storage_budget"]["directory"] = directory
    if config.get("alerts") is not None:
        config["alerts"]["file"] = os.path.join(directory, "alerts.jsonl")

    publish_config(directory, config, False, args.bin, args.venue, args.symbol, execution=True)
    return {"config": os.path.join(directory, "config.json"), "symbol": args.symbol, "instruments_sha256": digest}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--venue", required=True, choices=["binance"])
    ap.add_argument("--symbol", required=True)
    ap.add_argument("--bin", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "exchange-connectors"), help="installed runtime executable")
    ap.add_argument("--out", required=True)
    ap.add_argument("--live-policy", help="reviewed Live account and funding authority for a fresh instance")
    ap.add_argument("--policy", help="operating and resource policy for first installation")
    ap.add_argument("--replace", action="store_true", help="overwrite an existing DIR/config.json")
    ap.add_argument("--server-uncertainty-ms", type=int,
                    help="operator-declared server clock uncertainty bound, verified at runtime")
    ap.add_argument("--exclusive-request-scopes", action="store_true",
                    help="affirm exclusive use of every configured IP/account/WS request scope")
    a = ap.parse_args(argv)
    try:
        target = os.path.join(os.path.abspath(a.out), "config.json")
        out = os.path.abspath(a.out)
        if a.live_policy:
            if a.policy or a.replace or not a.exclusive_request_scopes or not a.server_uncertainty_ms:
                raise Refused("Live first install needs exclusive request scopes and clock uncertainty")
            os.makedirs(out, mode=0o750, exist_ok=True)
            print(json.dumps(prepare_live(a, out), indent=1))
            return 0
        if a.server_uncertainty_ms is None or not a.exclusive_request_scopes:
            raise Refused("Live Shadow requires --server-uncertainty-ms and --exclusive-request-scopes")
        if a.policy and a.replace:
            raise Refused("first installation cannot replace an existing instance")
        os.makedirs(out, mode=0o750, exist_ok=True)
        if a.policy:
            if os.listdir(out):
                raise Refused("first installation requires an empty instance directory")
            with open(a.policy) as f:
                policy = json.load(f)
        else:
            if not a.replace:
                raise Refused("use --policy for first installation or --replace for rules refresh")
            with open(target) as f:
                c = json.load(f)
            public_only(c, target)
            if (c["binding"]["venue"] != a.venue or c["binding"]["environment"] != "live"
                    or c["binding"]["contract"]["identity"]["instrument"] != a.symbol):
                raise Refused("instance identity differs from the requested live instrument")
        body, digest = read_instruments(a.bin, a.venue, a.symbol, out)
        rules, (num, den), limits, band, market_rules = binance(body, a.symbol)
        check_rules(rules)
        identity = market_identity(body, a.symbol)
        if a.policy:
            c = initial_config(policy, a.venue, a.symbol, rules, out, identity)
            public_only(c, a.policy)
        timeout = c["timeout_ms"]
        refresh = max(60_000, timeout)
        c["official_rules"] = official_rules_policy(refresh, refresh + 8 * timeout, timeout)
        # The service needs money_decimals >= price + quantity decimals, or it
        # cannot represent price x quantity exactly and refuses the contract.
        # Raise the instance's scale to fit exact price-times-quantity products.
        product = rules["units"]["price_decimals"] + rules["units"]["quantity_decimals"]
        base = c["core"]["contract"]["money_decimals"]
        if c["binding"]["contract"]["money_decimals"] != base:
            raise Refused("the instance's binding and core money_decimals differ")
        money = max(base, product)
        installed_lifecycle = c.get("model_lifecycle")
        if installed_lifecycle is not None:
            bound = c["core"]["mandate"]
            if "PLACEHOLDER" in bound["provenance"].upper():
                raise Refused("lifecycle requires an explicitly reviewed capital/loss/inventory scope; the packaged PLACEHOLDER mandate is never a live model input")
            if c["core"]["contract"]["identity"]["instrument"] != a.symbol:
                raise Refused("lifecycle cannot transfer an existing capital/inventory scope to another symbol")
            if money != base or rules["units"]["quantity_decimals"] != c["core"]["contract"]["limits"]["units"]["quantity_decimals"]:
                raise Refused("lifecycle monetary/quantity atom units differ from template; supply a reviewed scope in the venue's actual units")
        if money > 18:
            raise Refused("price and quantity decimals together (%d) exceed the 18 money decimals the service supports" % product)
        scale = 10 ** (money - base)
        mandate = c["core"]["mandate"]
        for field in ("loss_reference_equity_product_atoms", "protected_product_atoms",
                      "maximum_loss_product_atoms",
                      "experiment_loss_product_atoms"):
            mandate[field] *= scale
        # core.mandate.operating is in money units per second: no rescaling.
        if mandate["capital_authorization"]["basis"] == "dedicated_amount":
            mandate["capital_authorization"]["limit_product_atoms"] *= scale
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            if any(contract["identity"].get(key) != value for key, value in identity.items()):
                raise Refused("market identity changed; existing evidence cannot be rebound")
            version = contract["limits"].get("version", contract["identity"].get("rules_version", 1))
            contract["limits"] = dict(rules, version=version)
            contract["market_limits"] = dict(market_rules, version=version) if market_rules is not None else None
            contract["multiplier_numerator"], contract["multiplier_denominator"] = num, den
            contract["money_decimals"] = money
            if band is None:
                contract.pop("price_band", None)
            else:
                contract["price_band"] = dict(band)
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            contract["fee_schedule"] = None
            contract["maintenance"] = []
        evaluation_t = mandate.get("expires_ns") if installed_lifecycle is not None else None
        c["core"]["mandate"] = unapproved_shadow_mandate(mandate, evaluation_t)
        c["core"]["mandate"]["provenance"] = "public-shadow-observation-only; limits from %s %s sha256 %s" % (
            a.venue, "/fapi/v1/exchangeInfo", digest)
        if a.policy:
            initialize_shadow_learning(c, rules, out)
        elif installed_lifecycle is None or c.get("public_learning") is None:
            raise Refused("legacy learning contract requires a fresh instance directory")
        check_learning_contract(c.get("model_lifecycle"), c.get("public_learning"))
        rebuild_request_limits(c["core"]["requests"], limits)
        c["public_requests"] = public_request_policy(
            c["core"]["requests"]["budget"]["limits"],
            timeout, a.server_uncertainty_ms)
        c["core_wal"] = os.path.join(out, "core.wal")
        c["stop_file"] = os.path.join(out, "stop")
        if c.get("storage_budget") is not None:
            c["storage_budget"]["directory"] = out
        if c.get("runlog") is not None:
            c["runlog"]["directory"] = os.path.join(out, "runlog")
        if c.get("alerts") is not None:
            c["alerts"]["file"] = os.path.join(out, "alerts.jsonl")
        public_only(c, "the generated config")
        os.makedirs(out, mode=0o750, exist_ok=True)
        publish_config(out, c, a.replace, a.bin, a.venue, a.symbol)
    except Refused as e:
        print("mm-mkconfig: refused: %s" % e, file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError, TypeError) as e:
        print("mm-mkconfig: error: %s: %s" % (type(e).__name__, e), file=sys.stderr)
        return 1
    print(json.dumps({"config": target, "venue": a.venue, "symbol": a.symbol, "limits": rules,
                      "multiplier": [num, den], "instruments_sha256": digest}, indent=1))
    return 0


if __name__ == "__main__":
    sys.exit(main())
