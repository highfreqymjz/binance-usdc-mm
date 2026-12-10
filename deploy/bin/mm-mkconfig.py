#!/usr/bin/env python3
"""Provision an independently authorized Live execution instance.

usage: mm-mkconfig.py --venue binance --symbol SYMBOL [--bin PATH]
                      --out DIR --live-policy PATH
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
exact decimal on the grid. Monetary values must be explicit in the template.
The installed runtime performs the public API read.
Rule freshness is local. Runtime official reads fetch and validate current rules.
"""
import argparse
import decimal
import re
import shutil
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


WS_WEIGHT_PREFIX = "ws-fapi-used-weight-"
UNIT_MS = {"SECOND": ("s", 1_000), "MINUTE": ("m", 60_000), "HOUR": ("h", 3_600_000), "DAY": ("d", 86_400_000)}


def read_ws_limits(binary, venue, symbol, directory):
    """The WebSocket API's own request-weight windows, read at deployment as
    exchangeInfo gives the REST ones: the rateLimits of one unsigned
    session.status on the command endpoint (the runtime calibrates them on
    every answer). No windows read: the configuration is refused."""
    result = subprocess.run([binary, "--venue", venue, "--environment", "live", "--symbol", symbol,
                             "ws-limits", "--state-dir", directory], stdout=subprocess.PIPE, check=False)
    if result.returncode:
        raise Refused(f"ws-limits read exited with status {result.returncode}")
    evidence = json.loads(result.stdout)
    if (not isinstance(evidence, dict) or evidence.get("schema") != "mm-ws-limits-v1"
            or evidence.get("venue") != venue or evidence.get("environment") != "live"
            or evidence.get("status") != 200 or not isinstance(evidence.get("rate_limits"), list)):
        raise Refused("ws-limits evidence differs from the requested read")
    windows = {}
    for row in evidence["rate_limits"]:
        if not isinstance(row, dict) or row.get("rateLimitType") != "REQUEST_WEIGHT":
            continue
        unit = UNIT_MS.get(row.get("interval"))
        number, limit = row.get("intervalNum"), row.get("limit")
        if (unit is None or isinstance(number, bool) or not isinstance(number, int) or number <= 0
                or isinstance(limit, bool) or not isinstance(limit, int) or limit <= 0):
            raise Refused("invalid WebSocket API REQUEST_WEIGHT rate limit: %r" % (row,))
        dimension = "%s%d%s" % (WS_WEIGHT_PREFIX, number, unit[0])
        if dimension in windows:
            raise Refused("duplicate WebSocket API rate limit dimension " + dimension)
        windows[dimension] = {"window_ms": number * unit[1], "capacity": limit}
    if not windows:
        raise Refused("the WebSocket API answer carries no REQUEST_WEIGHT limit")
    print("mm-mkconfig: WebSocket API request-weight windows %s (this read spent weight %r)"
          % (json.dumps(windows, sort_keys=True), evidence.get("weight_spent")), file=sys.stderr)
    return windows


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
    _, quote = linear_assets(one(rows, symbol, "symbol"))
    return {"settlement_currency": quote}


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
    venue_window = lambda k: k.startswith("x-mbx-") or k.startswith(WS_WEIGHT_PREFIX)
    budget["limits"] = {k: v for k, v in old_limits.items() if not venue_window(k)}
    budget["limits"].update(live)
    # Endpoint costs are protocol contracts; preserve stricter local floors
    # and apply each cost to every current window in the same sharing scope:
    # (REST IP weight, order count, WebSocket API IP weight). An ordinary
    # cancel is a ws-fapi order.cancel (weight 1 in the WebSocket pool); a
    # REST cancel also counts 1 there ("REST single/batch order
    # place/modify/cancel requests are counted against the same limit as
    # WebSocket API requests"); the command connection's handshake costs 5
    # and its session.logon 2 in that pool.
    protocol = {"cancel": (1, 0, 1), "ws_cancel": (0, 0, 1), "query": (1, 0, 0), "deadman": (10, 0, 0),
                "public_read": (20, 0, 0), "listen_key": (1, 0, 0),
                "place": (0, 1, 0), "amend": (0, 1, 0), "reduce": (0, 1, 0),
                "ws_command_handshake": (0, 0, 5), "ws_command_logon": (0, 0, 2),
                # order.status, "IP Weight 1" (Query-Order page, 2026-12-10).
                "ws_order_status": (0, 0, 1),
                # A light refresh's v2/account.status or v2/account.position,
                # "Weight: 5" each (Account-Information-V2, Position-Info-V2
                # pages, 2026-12-09; docs/OPERATIONS.md REST audit).
                "ws_account_read": (0, 0, 5)}
    command_costs = requests["command_costs"]
    for command in command_costs.keys() | protocol.keys():
        costs = command_costs.setdefault(command, {})
        weight, orders, ws_weight = protocol.get(command, (0, 0, 0))
        for dimension, cost in costs.items():
            if isinstance(cost, bool) or not isinstance(cost, int) or not 0 <= cost <= U64:
                raise Refused("invalid request cost for %s/%s" % (command, dimension))
            if dimension.startswith("x-mbx-used-weight-"):
                weight = max(weight, cost)
            elif dimension.startswith("x-mbx-order-count-"):
                orders = max(orders, cost)
            elif dimension.startswith(WS_WEIGHT_PREFIX):
                ws_weight = max(ws_weight, cost)
            elif dimension.startswith("x-mbx-"):
                raise Refused("unsupported request cost dimension: %s" % dimension)
        preserved = {k: v for k, v in costs.items() if not venue_window(k)}
        for dimension in live:
            if dimension.startswith("x-mbx-used-weight-"):
                cost = weight
            elif dimension.startswith(WS_WEIGHT_PREFIX):
                cost = ws_weight
            else:
                cost = orders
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


def initialize_public_learning(config, rules, origin):
    """Generate a fresh learning policy from the instance and official rules."""
    tick = rules["units"]["tick"]
    lot = rules["units"]["lot"]
    first_tick = max(1, (rules["min_price"] + tick - 1) // tick)
    last_tick = (rules["max_price"] or I64) // tick
    maximum_lots = rules["max_quantity"] // lot
    core = config["core"]
    # The oldest market a released model may decide on: three of the venue's
    # one-second reference/Mark publication periods, the bound the daemon
    # enforces with execution (daemon.rs MAXIMUM_EXECUTION_MARKET_AGE_NS).
    maximum_age = 3 * 1_000 * 1_000_000
    config["model_lifecycle"] = {}
    config["public_learning"] = {
        "time_origin_ns": origin,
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
    }


def check_learning_contract(lifecycle, public):
    """The Trader learns the public market law and the control in process."""
    if public is None and lifecycle is not None:
        raise Refused("model lifecycle requires a public learning policy: control learning consumes the market law")
    if public is None:
        return
    if "statistical_confidence" in public:
        # Retired: the learners decide by prospective scores and moment
        # estimates, not a confidence level (final closeout §6).
        raise Refused("public learning no longer takes statistical_confidence; regenerate the policy")


def public_request_policy(limits, transport_drain_ms, server_uncertainty_ms):
    for name, value in (("transport-drain-ms", transport_drain_ms),
                        ("server-uncertainty-ms", server_uncertainty_ms)):
        if isinstance(value, bool) or not isinstance(value, int) or not 0 < value <= U64:
            raise Refused("%s must be a positive u64 integer" % name)
    return {"bootstrap": {"exclusive_scopes": sorted(limits),
                          "transport_drain_ms": transport_drain_ms},
            "server_uncertainty_ms": server_uncertainty_ms}


def publish_config(directory, config, binary, venue, symbol):
    target = os.path.join(directory, "config.json")
    with tempfile.NamedTemporaryFile(mode="w", dir=directory, prefix=".config-", delete=False) as output:
        temp_path = output.name
        try:
            json.dump(config, output, indent=1)
            output.write("\n")
            output.flush()
            os.fchmod(output.fileno(), 0o640)
            os.fsync(output.fileno())
            check = subprocess.run([binary, "--venue", venue, "--environment", "live",
                                    "--symbol", symbol, "validate-execution", "--config", temp_path], stdout=subprocess.PIPE)
            if check.returncode:
                raise Refused("runtime rejected the generated configuration")
            try:
                os.link(temp_path, target)
            except FileExistsError as error:
                raise Refused(f"{target} already exists") from error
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
                "quantity_decimals", "capabilities", "mandate", "account_inception_ms", "fee_rounding_scale", "command_key"}
    if not isinstance(policy, dict) or set(policy) != required:
        raise Refused("Live policy requires " + ", ".join(sorted(required)))
    # The ws-fapi command connection's key type, declared by the approver in
    # the policy (mm-mkpolicy.py --command-key). Selection (final design R4
    # closing line 12): an already authorized Ed25519 key of this account is
    # preferred (ed25519: one session.logon per connection; every command
    # still carries timestamp and recvWindow); hmac only when the account has
    # no authorized Ed25519 key. This tool never creates, changes or reads a
    # key, nor opens a key file or the instance environment to choose.
    if policy["command_key"] not in ("hmac", "ed25519"):
        raise Refused("command_key must be hmac or ed25519 (the key type of the ws-fapi command connection)")
    if policy["command_key"] == "hmac":
        print("mm-mkconfig: review: command_key hmac: confirm this account has no already authorized "
              "Ed25519 API key; an existing authorized Ed25519 key is preferred (command_key ed25519, "
              "session.logon). No key is created or changed for this.", file=sys.stderr)
    if policy["account_product_access_confirmed"] is not True:
        raise Refused("account product eligibility must be confirmed")
    mandate = policy["mandate"]
    if (args.symbol != "SOLUSDC" or mandate.get("capital_authorization") != "dedicated_account_equity"
            or not isinstance(mandate.get("operating"), dict)):
        raise Refused("Live expects SOLUSDC and a dedicated account equity mandate")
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
    if type(observed.get("leverage")) is not int or observed["leverage"] != 5:
        raise Refused("SOLUSDC account leverage must be 5")
    observed_policy = {"leverage": observed["leverage"], "margin_mode": "isolated",
                       "position_mode": "one_way", "auto_add_margin": False}
    if observed_policy != policy["account_policy"]:
        raise Refused("actual account settings differ from the authorized leverage or margin policy")
    commission = read_evidence(*read, "commission", "/fapi/v1/commissionRate", True)
    tiers = read_evidence(*read, "leverage-bracket", "/fapi/v1/leverageBracket", True,
                          ("--money-decimals", str(money)))["normalized"]
    if tiers.get("money_decimals") != money or not tiers.get("maintenance"):
        raise Refused("missing account maintenance brackets in the authorized settlement scale")
    contract = {key: policy[key] for key in ("money_decimals", "account_policy", "capabilities")}
    contract.update(
        identity={"venue": args.venue, "instrument": args.symbol, "account": policy["account"],
                  **identity, "rules_version": 1, "model_version": 1, "mandate_version": 2},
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
        "timeout_ms": timeout, "ping_interval_ms": 390, "silence_timeout_ms": 1_500,
        "command_key": policy["command_key"],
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
                                   "maximum_pages": 32, "refresh_ms": 2_000, "health_ttl_ms": 5_000,
                                   "maximum_cycle_ms": 950, "light": {"full_refresh_ms": 120_000,
                                       "full_spacing_ms": 60_000, "full_valid_ms": 900_000,
                                       "commission_refresh_ms": 300_000}}},
    }


def size_core_wal(config, directory):
    """The Core WAL may use the instance disk. One segment stays free for the
    checkpoints and learning statistics; the Core's own soft watermark stops
    new risk before the hard limit."""
    segment = config["core_wal_segment_bytes"]
    wal = (shutil.disk_usage(directory).free - segment) // segment * segment
    if wal < 1 << 30:
        raise Refused(f"instance disk leaves {wal} bytes for the Core WAL")
    config["maximum_core_wal_bytes"] = wal


def prepare_live(args, directory):
    if os.listdir(directory):
        raise Refused("Live initialization requires a fresh Trader directory")
    if os.path.realpath(directory) != directory:
        raise Refused("Live Trader directory must be unaliased")
    with open(args.live_policy) as source:
        policy = json.load(source)
    body, digest = read_instruments(args.bin, args.venue, args.symbol, directory)
    rules, multiplier, limits, band, market = binance(body, args.symbol)
    check_rules(rules)
    config = live_initial_config(policy, args, rules, multiplier, band, market, directory, market_identity(body, args.symbol))
    limits.update(read_ws_limits(args.bin, args.venue, args.symbol, directory))
    rebuild_request_limits(config["core"]["requests"], limits)
    config["execution"].update(public_request_policy(config["core"]["requests"]["budget"]["limits"],
                                                      config["timeout_ms"], args.server_uncertainty_ms))
    origin = time.time_ns()
    if args.learning_import_config is not None:
        # The predecessor's evidence is in its model clock: an import needs
        # the same origin, or every public-law block is another policy's.
        with open(args.learning_import_config) as source:
            predecessor = json.load(source)
        public = predecessor.get("public_learning") or {}
        if not isinstance(public.get("time_origin_ns"), int):
            raise Refused("the predecessor configuration has no public learning clock origin")
        identity = (predecessor.get("binding") or {}).get("contract", {}).get("identity", {})
        if identity.get("instrument") != args.symbol:
            raise Refused("the predecessor learned another instrument; nothing would be imported")
        origin = public["time_origin_ns"]
        config["learning_import"] = {
            "source_config": os.path.realpath(args.learning_import_config),
            "source_checkpoint": os.path.realpath(args.learning_import_checkpoint),
        }
    initialize_public_learning(config, rules, origin)
    check_learning_contract(config["model_lifecycle"], config["public_learning"])
    for field, filename in (("core_wal", "core.wal"), ("stop_file", "stop"),
                            ("status_socket", "status.sock"), ("control_socket", "control.sock")):
        config[field] = os.path.join(directory, filename)
    config["execution"]["authority"] = os.path.join(directory, "authority.json")
    config["runlog"] = dict(config.get("runlog") or {}, directory=os.path.join(directory, "runlog"))
    size_core_wal(config, directory)

    publish_config(directory, config, args.bin, args.venue, args.symbol)
    return {"config": os.path.join(directory, "config.json"), "symbol": args.symbol, "instruments_sha256": digest}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--venue", required=True, choices=["binance"])
    ap.add_argument("--symbol", required=True)
    ap.add_argument("--bin", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "exchange-connectors"), help="installed runtime executable")
    ap.add_argument("--out", required=True)
    ap.add_argument("--live-policy", required=True, help="reviewed Live account and funding authority for a fresh instance")
    ap.add_argument("--server-uncertainty-ms", required=True, type=int,
                    help="operator-declared server clock uncertainty bound, verified at runtime")
    ap.add_argument("--exclusive-request-scopes", action="store_true",
                    help="affirm exclusive use of every configured IP/account/WS request scope")
    ap.add_argument("--learning-import-config", help="predecessor's config.json, offered once to the new ledger")
    ap.add_argument("--learning-import-checkpoint", help="predecessor's trader-learning-v*.json.gz")
    a = ap.parse_args(argv)
    try:
        if (a.learning_import_config is None) != (a.learning_import_checkpoint is None):
            raise Refused("a learning import needs both the predecessor's config and its checkpoint")
        if not a.exclusive_request_scopes or a.server_uncertainty_ms <= 0:
            raise Refused("Live first install needs exclusive request scopes and positive clock uncertainty")
        out = os.path.abspath(a.out)
        os.makedirs(out, mode=0o750, exist_ok=True)
        print(json.dumps(prepare_live(a, out), indent=1))
    except Refused as e:
        print("mm-mkconfig: refused: %s" % e, file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError, TypeError) as e:
        print("mm-mkconfig: error: %s: %s" % (type(e).__name__, e), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
