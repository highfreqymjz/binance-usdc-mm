#!/usr/bin/env python3
"""Create or refresh a public Shadow instance using the live exchangeInfo API.

usage: mm-mkconfig.py --venue binance --symbol SYMBOL [--bin PATH]
                      --out DIR --replace
                      --rules-refresh-ms N --rules-valid-for-ms N
                      --transport-drain-ms N --server-uncertainty-ms N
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
exact decimal on the grid. Refused as well, before and after: anything that is not a
public shadow (private, execution, control_socket, or any
order capability). WAL, stop file, runlog and alerts paths are placed under DIR.
The public generator leaves account fee_schedule null. Account-specific rates require an authenticated observation.
The public Shadow mandate can include economic limits for evaluation. Quote
sides, gross exposure and exit authorization must be explicitly null. The clock
may be bound to the lifecycle. Monetary values must be explicit in the template.
The installed runtime performs the public API read.
Rule freshness: the two required rule-age options are an operator policy, not
a Binance validity promise. The accepted age must exceed refresh + 4 * HTTP
timeout. Runtime official reads still fetch and validate the current rules.
"""
import argparse
import decimal
import re
import subprocess
import json
import os
import sys
import tempfile

D = decimal.Decimal
I64 = 2 ** 63 - 1
U64 = 2 ** 64 - 1


class Refused(Exception):
    pass


def read_instruments(binary, venue, symbol, directory):
    result = subprocess.run([binary, "--venue", venue, "--environment", "live",
                             "--symbol", symbol, "query", "instruments", "--state-dir", directory],
                            stdout=subprocess.PIPE, check=False)
    if result.returncode:
        raise Refused(f"instruments query exited with status {result.returncode}")
    evidence = json.loads(result.stdout, parse_float=D)
    if not isinstance(evidence, dict):
        raise Refused("invalid instruments query evidence")
    source = evidence.get("source")
    if (evidence.get("schema") != "mm-query-evidence-v1" or evidence.get("status") != 200
            or evidence.get("accepted") is not True or evidence.get("venue") != venue
            or evidence.get("environment") != "live" or evidence.get("symbol") != symbol
            or not isinstance(source, dict) or source.get("method") != "GET"
            or source.get("path") != "/fapi/v1/exchangeInfo" or source.get("authenticated") is not False
            or not re.fullmatch(r"[0-9a-f]{64}", str(source.get("body_sha256")))
            or not isinstance(evidence.get("payload"), dict)):
        raise Refused("instruments evidence does not match the requested public API read")
    return evidence["payload"], source["body_sha256"]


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
MANDATE_OPTIONAL = {"max_absolute_quantity_atoms", "economic_limits"}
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
    if value["expires_ns"] != evaluation_t:
        raise Refused("public Shadow evaluation T must equal the lifecycle T (or be null without lifecycle)")
    if not isinstance(value["provenance"], str) or not value["provenance"].strip():
        raise Refused("Shadow mandate requires explicit provenance")
    integer_fields = (MANDATE_VALUES - {"provenance", "capital_authorization"}) | {"max_absolute_quantity_atoms"}
    for key in integer_fields & fields:
        if isinstance(value[key], bool) or not isinstance(value[key], int):
            raise Refused("Shadow mandate requires an explicit integer for " + key)
    economics = value.get("economic_limits")
    if economics is not None:
        required_economics = {"minimum_net_profit_atoms", "maximum_loss_touch_probability"}
        if not isinstance(economics, dict) or not (
            required_economics <= set(economics) <= required_economics | {"off_ledger_cash"}
        ):
            raise Refused("economic_limits requires an explicit net profit floor and loss-touch probability")
        profit_floor = economics["minimum_net_profit_atoms"]
        loss_probability = economics["maximum_loss_touch_probability"]
        if type(profit_floor) is not int or not 0 <= profit_floor < (1 << 127):
            raise Refused("minimum_net_profit_atoms must be a nonnegative i128")
        if type(loss_probability) not in (int, float) or not 0 <= loss_probability <= 1:
            raise Refused("maximum_loss_touch_probability must be a number in [0, 1]")
        cash = economics.get("off_ledger_cash")
        if cash is not None:
            if not isinstance(cash, dict) or set(cash) != {"lower_atoms", "upper_atoms"}:
                raise Refused("off_ledger_cash requires lower_atoms and upper_atoms")
            lower, upper = cash["lower_atoms"], cash["upper_atoms"]
            if (
                type(lower) is not int or type(upper) is not int
                or not -(1 << 127) <= lower <= upper < (1 << 127)
            ):
                raise Refused("off_ledger_cash requires ordered i128 bounds")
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


LIFECYCLE_DERIVED = ("sizing", "maximum_inventory_lots", "loss_budget", "time_origin_ns", "expires_ns")


def lifecycle_policy(policy, core_mandate, rules, money_decimals, origin_ns, expires_ns):
    """The model_lifecycle policy of a full-scale instance.

    The operator's policy file gives the model's structure and its declared
    priors. What the account's evaluation scope decides is never taken from
    it: order sizes come from the reconciled account (`sizing`, never a lot
    table or a declared capital), the inventory scope from the explicit net limit or the public
    venue quantity domain, the path-loss budget
    from the declared maximum loss, and the clock from the two explicit
    instants. A policy that fixes any of those, hand-enters the market volume
    in front of an order, supplies its own physical Hawkes law, or leaves out
    the replacement policy is refused.
    """
    if not isinstance(policy, dict) or not isinstance(policy.get("mandate"), dict):
        raise Refused("lifecycle policy must be an object with a mandate object")
    m = policy["mandate"]
    given = [key for key in LIFECYCLE_DERIVED if key in m]
    if given:
        raise Refused("lifecycle mandate must not give %s: they are derived from core.mandate and the explicit instants" % ", ".join(given))
    if "order_lots" in m:
        raise Refused("lifecycle mandate must omit order_lots: quantities are derived from capital")
    if ("cumulative_depth_lots" in m or "depth_ahead_lots" in m or "queue_level_lots" in m or "queue_ahead_lots" in m or "post_offsets" in m
            or not (isinstance(m.get("depth_ahead_levels"), int) and m["depth_ahead_levels"] >= 1)):
        raise Refused("lifecycle mandate needs depth_ahead_levels (measured from the book) and derives queue depth and post offsets")
    joint = m.get("joint")
    if not isinstance(joint, dict):
        raise Refused("lifecycle mandate needs its joint contract")
    if joint.get("exit") is not None or not isinstance(joint.get("generated_exit"), dict):
        raise Refused("lifecycle mandate needs joint.generated_exit and a null joint.exit")
    # A null joint.reduce is derived by the model lifecycle from the seed
    # displayed depth of the opposing book for each size (NotIdentified).
    hypotheses = m.get("hypotheses")
    if not isinstance(hypotheses, list) or not hypotheses or any(
        not isinstance(hypothesis, dict) or hypothesis.keys() != {"id", "delay_multiplier", "prior"}
        for hypothesis in hypotheses
    ):
        raise Refused("lifecycle mandate hypotheses require id, delay_multiplier and prior")
    if not isinstance(policy.get("upgrade"), dict):
        raise Refused("lifecycle policy needs its upgrade (misfit monitoring and replacement) policy")
    for name, value in (("lifecycle-origin-ns", origin_ns), ("lifecycle-expires-ns", expires_ns)):
        if isinstance(value, bool) or not isinstance(value, int) or not 0 < value <= U64:
            raise Refused("%s must be a positive u64 integer" % name)
    if expires_ns <= origin_ns:
        raise Refused("lifecycle-expires-ns must follow lifecycle-origin-ns")
    lot = rules["units"]["lot"]
    # This generator creates public no-send configurations. When the
    # mandate omits a net limit, seed the model domain from the venue rules.
    # resolve_sizing narrows public Maker candidates to the smallest legal lot.
    inventory = core_mandate.get("max_absolute_quantity_atoms", rules["max_quantity"]) // lot
    if inventory < 1:
        raise Refused("core.mandate max_absolute_quantity_atoms is below one lot")
    out = json.loads(json.dumps(policy))
    m = out["mandate"]
    m.pop("order_lots", None)
    m["time_origin_ns"] = origin_ns
    m["expires_ns"] = expires_ns
    # Order sizes come from the account the seed state reconciled (the
    # model build reads its equity and free margin); public Shadow has no
    # account and values the venue's smallest legal order alone. Only the
    # mandate's protected floor is taken from the operator.
    m["sizing"] = {
        "protected_product_atoms": core_mandate["protected_product_atoms"],
    }
    m["maximum_inventory_lots"] = inventory
    # Money units, exactly: the declared loss in product atoms over the scale.
    m["loss_budget"] = float(D(core_mandate["maximum_loss_product_atoms"]) / (D(10) ** money_decimals))
    end = float(D(expires_ns - origin_ns) / D(10 ** 9))
    m["joint"]["options"]["end"] = end
    m["joint"]["generated_exit"]["options"]["end"] = end
    support = m.get("support")
    if not isinstance(support, dict):
        raise Refused("lifecycle mandate needs its support domain")
    support["maximum_inventory_lots"] = inventory
    support["maximum_order_lots"] = inventory
    return out


def public_only(c, where):
    lifecycle = c.get("model_lifecycle")
    evaluation_t = None
    if lifecycle is not None:
        mandate = lifecycle.get("mandate") if isinstance(lifecycle, dict) else None
        evaluation_t = mandate.get("expires_ns") if isinstance(mandate, dict) else None
        if isinstance(evaluation_t, bool) or not isinstance(evaluation_t, int) or evaluation_t <= 0:
            raise Refused("public lifecycle requires a finite positive evaluation T")
    unapproved_shadow_mandate((c.get("core") or {}).get("mandate"), evaluation_t)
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
    """Check the observation fields shared by the two Learner workers."""
    if lifecycle is None:
        return
    if public is None:
        raise Refused("model lifecycle requires a public learning policy")
    if not lifecycle.get("learner_directory"):
        raise Refused("public learning with a model lifecycle requires learner_directory")
    mandate = lifecycle["mandate"]
    for field in ("time_origin_ns", "schema", "imbalance_levels", "maximum_market_age_ns"):
        if field not in mandate or public.get(field) != mandate[field]:
            raise Refused(f"public learning and lifecycle observation contracts differ in {field}")
    if public.get("execution_latency_seconds") != lifecycle.get("execution_latency_seconds"):
        raise Refused("public learning and lifecycle execution latency differ")
    market_fields = (
        "minimum_spread_ticks", "maximum_spread_ticks", "minimum_reference",
        "maximum_reference", "minimum_official_mark", "maximum_official_mark",
    )
    for field in market_fields:
        if field not in mandate["support"] or (public.get("support") or {}).get(field) != mandate["support"][field]:
            raise Refused(f"public learning and lifecycle market support differ in {field}")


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


def initial_config(policy, venue, symbol, rules, directory):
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
               "maximum_core_wal_bytes", "maximum_evidence_wal_bytes", "storage_budget",
               "core_wal_segment_bytes", "evidence_wal_segment_bytes", "runlog", "alerts",
               "evidence_wal_retained_segments", "core_wal_checkpoint", "wal_group_commit"}
    if not isinstance(runtime, dict) or runtime.keys() - allowed:
        raise Refused("unexpected first-install runtime settings")
    caps = dict.fromkeys(("post_only", "cancel", "amend_loses_priority", "reduce_only_limit",
                          "reduce_only_market"), False)
    contract = {key: policy[key] for key in ("money_decimals", "account_policy",
                "exit_reserve_numerator", "exit_reserve_denominator")}
    contract.update(identity={"venue": venue, "instrument": symbol, "account": policy["account"],
                              "settlement_currency": "USDC", "rules_version": 1,
                              "model_version": 1, "mandate_version": 1},
                    capabilities=caps, maintenance=[], fee_schedule=None, limits=dict(rules, version=1))
    return dict(runtime, private=False, binding={"venue": venue, "environment": "live",
                "deployment": policy["deployment"], "contract": dict(contract)},
                core=dict(core, contract=dict(contract)), status_socket=os.path.join(directory, "status.sock"))


def publish_config(directory, config, replace, binary, venue, symbol):
    target = os.path.join(directory, "config.json")
    with tempfile.NamedTemporaryFile(mode="w", dir=directory, prefix=".config-", delete=False) as output:
        temp_path = output.name
        try:
            json.dump(config, output, indent=1)
            output.write("\n")
            output.flush()
            # The credential-free Learner reads the Trader's public config via group mm.
            os.fchmod(output.fileno(), 0o640)
            os.fsync(output.fileno())
            check = subprocess.run([binary, "--venue", venue, "--environment", "live", "--symbol", symbol,
                                    "shadow", "--config", temp_path, "--validate-only"], stdout=subprocess.PIPE)
            if check.returncode:
                raise Refused("runtime rejected the generated Shadow configuration")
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


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--venue", required=True, choices=["binance"])
    ap.add_argument("--symbol", required=True)
    ap.add_argument("--bin", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "exchange-connectors"), help="installed runtime executable")
    ap.add_argument("--out", required=True)
    ap.add_argument("--policy", help="operating and resource policy for first installation")
    ap.add_argument("--replace", action="store_true", help="overwrite an existing DIR/config.json")
    ap.add_argument("--rules-refresh-ms", required=True, type=int,
                    help="operator-selected official rules refresh period, in milliseconds")
    ap.add_argument("--rules-valid-for-ms", required=True, type=int,
                    help="operator maximum accepted rule age; not a venue validity promise")
    ap.add_argument("--transport-drain-ms", required=True, type=int,
                    help="explicit upper bound on previously dispatched request drain time")
    ap.add_argument("--server-uncertainty-ms", required=True, type=int,
                    help="operator-declared server clock uncertainty bound, verified at runtime")
    ap.add_argument("--exclusive-request-scopes", required=True, action="store_true",
                    help="affirm exclusive use of every configured IP/account/WS request scope")
    ap.add_argument("--public-learning", help="public market learning policy file (observation contract and resource bounds; no economic scope). The learner-evidence process then learns the market from this instance's committed Core WAL; its directory defaults to DIR/public-learner")
    ap.add_argument("--public-learning-origin-ns", type=int, help="fixed time origin of the public learner's model clock (ns); required with --public-learning")
    ap.add_argument("--core-archive-max-bytes", type=int, help="limit archived Core WAL bytes (core_archive_retention). Core WAL for an authorized operating period is retained. Omit to keep every archived segment.")
    ap.add_argument("--evidence-archive-max-bytes", type=int, help="limit archived Evidence WAL bytes (evidence_archive_retention). Omit to keep every archived segment.")
    ap.add_argument("--lifecycle", help="model_lifecycle policy file (structure and declared priors); with the two instants below the service builds and installs its own full-scale model")
    ap.add_argument("--lifecycle-origin-ns", type=int, help="fixed time origin of the model clock (ns)")
    ap.add_argument("--lifecycle-expires-ns", type=int, help="absolute end of the public no-send evaluation (ns); funding settlement times come from market observations")
    a = ap.parse_args(argv)
    if (a.public_learning is None) != (a.public_learning_origin_ns is None):
        ap.error("--public-learning and --public-learning-origin-ns go together")
    if len({a.lifecycle is None, a.lifecycle_origin_ns is None, a.lifecycle_expires_ns is None}) != 1:
        ap.error("--lifecycle, --lifecycle-origin-ns and --lifecycle-expires-ns go together")
    try:
        target = os.path.join(os.path.abspath(a.out), "config.json")
        out = os.path.abspath(a.out)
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
        if a.policy:
            c = initial_config(policy, a.venue, a.symbol, rules, out)
            public_only(c, a.policy)
        c["official_rules"] = official_rules_policy(
            a.rules_refresh_ms, a.rules_valid_for_ms, c["timeout_ms"])
        # The service needs money_decimals >= price + quantity decimals, or it
        # cannot represent price x quantity exactly and refuses the contract.
        # Raise the instance's scale to fit exact price-times-quantity products.
        product = rules["units"]["price_decimals"] + rules["units"]["quantity_decimals"]
        base = c["core"]["contract"]["money_decimals"]
        if c["binding"]["contract"]["money_decimals"] != base:
            raise Refused("the instance's binding and core money_decimals differ")
        money = max(base, product)
        installed_lifecycle = c.get("model_lifecycle")
        if a.lifecycle is not None or installed_lifecycle is not None:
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
        if (economics := mandate.get("economic_limits")) is not None:
            economics["minimum_net_profit_atoms"] *= scale
            if (cash := economics.get("off_ledger_cash")) is not None:
                cash["lower_atoms"] *= scale
                cash["upper_atoms"] *= scale
                if cash["lower_atoms"] < -(1 << 127) or cash["upper_atoms"] >= (1 << 127):
                    raise Refused("off_ledger_cash exceeds i128 after converting money units")
        if mandate["capital_authorization"]["basis"] == "dedicated_amount":
            mandate["capital_authorization"]["limit_product_atoms"] *= scale
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            contract["identity"]["instrument"] = a.symbol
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
        evaluation_t = installed_lifecycle["mandate"]["expires_ns"] if installed_lifecycle is not None else None
        c["core"]["mandate"] = unapproved_shadow_mandate(mandate, evaluation_t)
        c["core"]["mandate"]["provenance"] = "public-shadow-observation-only; limits from %s %s sha256 %s" % (
            a.venue, "/fapi/v1/exchangeInfo", digest)
        if a.lifecycle is not None:
            if c.get("model_lifecycle") is not None:
                raise Refused("the instance already names a model: a lifecycle is given with --lifecycle only")
            with open(a.lifecycle) as f:
                policy = json.load(f)
            c["model_lifecycle"] = lifecycle_policy(
                policy, c["core"]["mandate"], rules, money, a.lifecycle_origin_ns, a.lifecycle_expires_ns)
            # The evaluation clock is not trading authorization: this file
            # remains private=false, without execution/credentials/capabilities,
            # and all order/exposure/exit permission fields remain null.
            c["core"]["mandate"]["expires_ns"] = a.lifecycle_expires_ns
            sys.stderr.write(
                "mm-mkconfig: public no-send lifecycle and Core evaluation T both set to %d ns; "
                "no order/exposure/exit authorization has been granted.\n" % a.lifecycle_expires_ns)
        for field, limit in (("core_archive_retention", a.core_archive_max_bytes),
                             ("evidence_archive_retention", a.evidence_archive_max_bytes)):
            if limit is not None:
                if isinstance(limit, bool) or not 0 < limit <= U64:
                    raise Refused(f"{field}: maximum bytes must be a positive u64 integer")
                c[field] = {"maximum_bytes": limit, "maximum_segments": None}
        if a.public_learning is not None:
            with open(a.public_learning) as f:
                public = json.load(f)
            if not isinstance(public, dict):
                raise Refused("public learning policy must be an object")
            if "time_origin_ns" in public:
                raise Refused("public learning time_origin_ns is given by --public-learning-origin-ns")
            if isinstance(a.public_learning_origin_ns, bool) or not 0 < a.public_learning_origin_ns <= U64:
                raise Refused("public-learning-origin-ns must be a positive u64 integer")
            public["time_origin_ns"] = a.public_learning_origin_ns
            lifecycle = c.get("model_lifecycle")
            learner_dir = lifecycle.get("learner_directory") if lifecycle else None
            default_directory = (
                os.path.join(learner_dir, "public") if learner_dir
                else os.path.join(out, "public-learner")
            )
            public.setdefault("directory", default_directory)
            if not os.path.isabs(public["directory"]):
                raise Refused("public learning directory must be absolute")
            c["public_learning"] = public
        check_learning_contract(c.get("model_lifecycle"), c.get("public_learning"))
        rebuild_request_limits(c["core"]["requests"], limits)
        c["public_requests"] = public_request_policy(
            c["core"]["requests"]["budget"]["limits"],
            a.transport_drain_ms, a.server_uncertainty_ms)
        c["core_wal"] = os.path.join(out, "core.wal")
        c["evidence_wal"] = os.path.join(out, "evidence.wal")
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
