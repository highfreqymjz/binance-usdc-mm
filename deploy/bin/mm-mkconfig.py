#!/usr/bin/env python3
"""Provision the continuously operating Live execution instance.

usage: mm-mkconfig.py --venue binance --symbol SOLUSDC [--bin PATH]
                      --out DIR --policy PATH

Without upgrade flags, provision a fresh instance. Upgrade modes validate
the existing instance offline using the incoming release's CLI.
The runtime normalizes exchange filters, costs, limits and account evidence.
"""
import argparse
import hashlib
from pathlib import Path
import runpy
import stat
import re
import shutil
import subprocess
import json
import os
import sys
import tempfile
import time

class Refused(Exception):
    pass


def read_evidence(binary, venue, symbol, directory, bounds, query, path, private=False, extra=(), symbol_scoped=True):
    result = subprocess.run([binary, "--venue", venue, "--environment", "live",
                             "--symbol", symbol, *bounds, "query", query, "--state-dir", directory, *extra],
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


def read_ws_limits(binary, venue, symbol, directory, bounds):
    """The WebSocket API's own request-weight windows, read at deployment as
    exchangeInfo gives the REST ones: the rateLimits of one unsigned
    session.status on the command endpoint (the runtime calibrates them on
    every answer). No windows read: the configuration is refused."""
    result = subprocess.run([binary, "--venue", venue, "--environment", "live", "--symbol", symbol,
                             *bounds, "ws-limits", "--state-dir", directory], stdout=subprocess.PIPE, check=False)
    if result.returncode:
        raise Refused(f"ws-limits read exited with status {result.returncode}")
    evidence = json.loads(result.stdout)
    if (not isinstance(evidence, dict) or evidence.get("schema") != "mm-ws-limits-v1"
            or evidence.get("venue") != venue or evidence.get("environment") != "live"
            or evidence.get("status") != 200 or not isinstance(evidence.get("rate_limits"), list)):
        raise Refused("ws-limits evidence differs from the requested read")
    if not evidence["limits"]:
        raise Refused("missing WebSocket request-weight limits")
    return evidence


def one(items, symbol, key):
    found = [i for i in items if isinstance(i, dict) and i.get(key) == symbol]
    if not found:
        raise Refused("%s is not listed in the instruments file" % symbol)
    if len(found) > 1:
        raise Refused("%s is listed more than once" % symbol)
    return found[0]


def bootstrap(limits, last_rest, ws):
    # Only the last REST answer can attest to usage after all REST reads.
    def reading(source, counters):
        return {"requested_ms": source["requested_at_ms"], "received_ms": source["received_at_ms"],
                "counts": {k: v for k, v in counters.items() if k in limits}}

    return {"exclusive_scopes": sorted(limits),
            "readings": [reading(last_rest["source"], last_rest["counters"]), reading(ws, ws["counters"])]}


def validate_config(binary, venue, symbol, path, size):
    check = subprocess.run([binary, "--venue", venue, "--environment", "live",
                            "--symbol", symbol, "--maximum-bytes", str(size),
                            "validate-execution", "--config", path], stdout=subprocess.PIPE)
    if check.returncode:
        raise Refused("runtime rejected the instance configuration")


def sync_directory(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def publish_config(directory, config, binary, venue, symbol):
    target = os.path.join(directory, "config.json")
    with tempfile.NamedTemporaryFile(mode="w", dir=directory, prefix=".config-") as output:
        json.dump(config, output, indent=1, allow_nan=False)
        output.write("\n")
        output.flush()
        os.fchmod(output.fileno(), 0o640)
        os.fsync(output.fileno())
        validate_config(binary, venue, symbol, output.name, os.fstat(output.fileno()).st_size)
        try:
            os.link(output.name, target)
        except FileExistsError as error:
            raise Refused(f"{target} already exists") from error
    sync_directory(directory)


# Only deployment understands removed fields. The running service accepts
# exactly the current schema and never substitutes a first-install config.
RETIRED_SCHEDULING = {
    "maximum_drain_ms", "idle_park_ms", "status_interval_ms", "exclusive_window_lookahead_ms",
    "renewal_retry_ms", "stream_read_batch", "watchdog_poll_ms",
}


def upgrade(args, directory):
    release = Path(__file__).resolve().parents[1]
    manifest = runpy.run_path(str(release / "bin/mm-release-manifest.py"))
    if (Path(args.bin).resolve() != release / "bin/exchange-connectors"
            or Path(args.policy).resolve() != release / "live.json"
            or os.path.realpath(directory) != directory):
        raise Refused("upgrade requires the installed release and an unaliased instance")
    path = Path(directory) / "config.json"
    info = path.lstat()
    original = manifest["approved_config"](release, path)
    config = json.loads(original, object_pairs_hook=manifest["unique_object"])
    policy = json.loads((release / "live.json").read_bytes(), object_pairs_hook=manifest["unique_object"])
    execution = config["execution"]
    if any(Path(config[key]).parent != path.parent for key in ("core_wal", "stop_file")):
        raise Refused("instance paths disagree with deployment")
    if "scheduling" not in execution:
        execution["scheduling"] = policy["scheduling"]
        changed = True
    else:
        schedule = execution["scheduling"]
        if not isinstance(schedule, dict):
            raise Refused("invalid execution.scheduling")
        # The first published schedule predates explicit recovery and
        # watchdog limits. Only upgrade that complete field set.
        if set(schedule) == {"decision_ms", "delivery_margin_ms", "maximum_drain_ms",
                             "idle_park_ms", "status_interval_ms", "exclusive_window_lookahead_ms",
                             "renewal_retry_ms"}:
            for key in ("maximum_unconverged_cycles", "maximum_recovery_backoff_ms",
                        "watchdog_maximum_source_records"):
                schedule[key] = policy["scheduling"][key]
        changed = bool(RETIRED_SCHEDULING.intersection(schedule))
        for field in RETIRED_SCHEDULING:
            schedule.pop(field, None)
    if set(execution["scheduling"]) != set(policy["scheduling"]):
        raise Refused("incomplete or unknown scheduling fields")
    candidate = (json.dumps(config, indent=1, allow_nan=False) + "\n").encode() if changed else original
    if len(candidate) > policy["maximum_record_bytes"]:
        raise Refused("upgraded config exceeds the launcher's byte bound")
    # Bind both the input and exact reviewed output across the stop.
    token = hashlib.sha256(original).hexdigest() + ":" + hashlib.sha256(candidate).hexdigest()
    if args.apply_upgrade is not None and args.apply_upgrade != token:
        raise Refused("instance configuration changed since preflight")
    if changed and (info.st_nlink != 1 or info.st_uid != os.geteuid() or info.st_gid != os.getegid()):
        raise Refused("cannot safely replace a linked or differently owned config")
    if not changed:
        validate_config(args.bin, args.venue, args.symbol, path, len(original))
        if manifest["approved_config"](release, path) != original:
            raise Refused("config changed during validation")
        return token
    with tempfile.NamedTemporaryFile(dir=directory, prefix=".upgrade-", delete=False) as output:
        temp = Path(output.name)
        try:
            output.write(candidate)
            output.flush()
            os.fchmod(output.fileno(), stat.S_IMODE(info.st_mode))
            os.fsync(output.fileno())
            validate_config(args.bin, args.venue, args.symbol, temp, len(candidate))
            if manifest["approved_config"](release, path) != original or path.lstat().st_ctime_ns != info.st_ctime_ns:
                raise Refused("config changed during validation")
            if args.apply_upgrade is not None:
                os.replace(temp, path)
                sync_directory(directory)
        finally:
            temp.unlink(missing_ok=True)
    return token


# Binance USDⓈ-M reports trade commissions with 8 decimal places.
BINANCE_FEE_ROUNDING_SCALE = 8
# Every order type the Trader sends on Binance USDⓈ-M (GTX quotes, modify,
# cancel, IOC and MARKET reduce-only); instrument.rs checks each against
# the symbol's exchangeInfo at load.
BINANCE_CAPABILITIES = {"post_only": True, "cancel": True, "amend_loses_priority": True,
                        "reduce_only_limit": True, "reduce_only_market": True}


def live_initial_config(policy, args, spec, directory, bounds):
    name = os.path.basename(directory)
    rules = spec["rules"]
    units = rules["units"]
    money = max(units["price_decimals"] + units["quantity_decimals"], BINANCE_FEE_ROUNDING_SCALE)
    settlement = spec["settlement_currency"]
    if rules["symbol"] != args.symbol or not 0 <= spec["liquidation_fee_18"] <= 10**18:
        raise Refused("invalid instrument identity or liquidation fee")
    # The first authenticated read provides the new instance's inception timestamp.
    read = (args.bin, args.venue, args.symbol, directory, bounds)
    account_evidence = read_evidence(*read, "account-config", "/fapi/v1/accountConfig", True, symbol_scoped=False)
    account = account_evidence["payload"]
    inception = account_evidence["source"]["requested_at_ms"]
    if account.get("canTrade") is not True or account.get("multiAssetsMargin") is not False or account.get("dualSidePosition") is not False:
        raise Refused("Live requires a trade-enabled single-asset one-way account")
    rows = read_evidence(*read, "symbol-config", "/fapi/v1/symbolConfig", True)["payload"]
    observed = one(rows, args.symbol, "symbol")
    auto_add = observed.get("isAutoAddMargin")
    if observed.get("marginType") != "ISOLATED" or not (auto_add is False or auto_add == "false"):
        raise Refused("Live requires isolated margin with automatic margin addition disabled")
    if type(observed.get("leverage")) is not int or observed["leverage"] != policy["leverage"]:
        raise Refused("actual leverage differs from the authorized policy")
    commission = read_evidence(*read, "commission", "/fapi/v1/commissionRate", True)
    brackets = read_evidence(*read, "leverage-bracket", "/fapi/v1/leverageBracket", True,
                             ("--money-decimals", str(money)))
    tiers = brackets["normalized"]
    if tiers.get("money_decimals") != money or not tiers.get("maintenance"):
        raise Refused("missing account maintenance brackets in the authorized settlement scale")
    contract = dict(
        money_decimals=money, capabilities=BINANCE_CAPABILITIES,
        account_policy=dict(leverage=observed["leverage"], margin_mode="isolated",
                            position_mode="one_way", auto_add_margin=False),
        identity=dict(venue=args.venue, instrument=args.symbol, account=name,
                      settlement_currency=settlement, rules_version=rules["version"], model_version=1, mandate_version=2),
        limits=rules, market_limits=spec["market_rules"], liquidation_fee_18=spec["liquidation_fee_18"],
        multiplier_numerator=1, multiplier_denominator=1, maintenance=tiers["maintenance"],
        fee_schedule=dict(commission["normalized"], venue=args.venue, instrument=args.symbol, account=name,
                          fee_currency=settlement, rounding_scale=BINANCE_FEE_ROUNDING_SCALE,
                          effective_ms=commission["source"]["received_at_ms"], expires_ms=None, version=1,
                          source="commissionRate:" + commission["source"]["body_sha256"], eligible=True),
    )
    if spec["price_band"] is not None:
        contract["price_band"] = spec["price_band"]
    ws = read_ws_limits(*read)
    limits = spec["limits"]
    if limits.keys() & ws["limits"].keys():
        raise Refused("overlapping REST and WebSocket weight dimensions")
    limits.update(ws["limits"])
    costs = spec["command_costs"]
    for kind, windows in ws["command_costs"].items():
        costs.setdefault(kind, {}).update(windows)
    configured_requests = {
        "command_costs": costs,
        "budget": {
            "version": 1, "limits": limits, "token_buckets": {}, "token_states": {},
            "last_serial": 0, "protected": {}, "usage": {}, "reservations": {},
            "latest_server_lower_ms": 0, "blocked_until_ms": 0,
            "throttle": {"margin_ms": policy["throttle_margin_ms"], "maximum_ms": spec["maximum_ban_ms"]},
            "throttle_streak": 0,
        },
    }
    mandate = {"operating": {}, "provenance": "mm-mkconfig continuous operation",
               "quote_sides": {"bid": True, "ask": True}, "exit_policy": "reduce-only"}
    return {
        # Request timeout, ping, silence and reconnection are derived at load
        # (daemon::derive_network_timing); none is configured.
        "wal_tail_policy": "strict",
        "command_key": policy["command_key"],
        "maximum_record_bytes": policy["maximum_record_bytes"],
        "core_wal_segment_bytes": policy["core_wal_segment_bytes"],
        "binding": {"venue": args.venue, "environment": "live", "deployment": name, "contract": contract},
        "core": {"contract": contract, "mandate": mandate, "requests": configured_requests,
                 "safety_policy": policy["safety_policy"]},
        "execution": {"emergency_only": False, "owner": "live-" + name, "clock_epoch": name,
                      "lease_ms": policy["lease_ms"], "maximum_admission_ms": policy["maximum_admission_ms"],
                      "scheduling": policy["scheduling"], "bootstrap": bootstrap(limits, brackets, ws),
                      "recovery": {"inception_ms": inception, "health_ttl_ms": policy["safety_policy"]["health_ttl_ms"],
                                   "maximum_cycle_ms": policy["maximum_cycle_ms"],
                                   "light": {"full_valid_ms": policy["full_valid_ms"]}}},
        "model_lifecycle": {},
        "public_learning": {"time_origin_ns": time.time_ns()},
        "runlog": dict(policy["runlog"], directory=os.path.join(directory, "runlog")),
    }


def size_core_wal(config, directory, minimum):
    """The Core WAL may use the instance disk. One segment stays free for the
    checkpoints and learning statistics; the Core's own soft watermark stops
    new risk before the hard limit."""
    segment = config["core_wal_segment_bytes"]
    wal = (shutil.disk_usage(directory).free - segment) // segment * segment
    if wal < minimum:
        raise Refused(f"instance disk leaves {wal} bytes for the Core WAL")
    config["maximum_core_wal_bytes"] = wal


def prepare_live(args, directory):
    if os.listdir(directory):
        raise Refused("Live initialization requires a fresh Trader directory")
    if os.path.realpath(directory) != directory:
        raise Refused("Live Trader directory must be unaliased")
    with open(args.policy, encoding="utf-8") as source:
        policy = json.load(source)
    if policy["symbol"] != args.symbol or policy["command_key"] not in ("hmac", "ed25519"):
        raise Refused("symbol or signing method differs from the live policy")
    for field in ("minimum_wal_bytes", "core_wal_segment_bytes", "leverage"):
        if type(policy[field]) is not int or policy[field] <= 0:
            raise Refused("invalid live policy field " + field)
    bounds = ("--maximum-bytes", str(policy["maximum_record_bytes"]),
              "--timeout-ms", str(policy["maximum_cycle_ms"]))
    evidence = read_evidence(args.bin, args.venue, args.symbol, directory, bounds, "instruments", "/fapi/v1/exchangeInfo")
    config = live_initial_config(policy, args, evidence["normalized"], directory, bounds)
    for field, filename in (("core_wal", "core.wal"), ("stop_file", "stop"),
                            ("status_socket", "status.sock"), ("control_socket", "control.sock")):
        config[field] = os.path.join(directory, filename)
    config["execution"]["authority"] = os.path.join(directory, "authority.json")
    size_core_wal(config, directory, policy["minimum_wal_bytes"])
    publish_config(directory, config, args.bin, args.venue, args.symbol)
    return {"config": os.path.join(directory, "config.json"), "symbol": args.symbol, "instruments_sha256": evidence["source"]["body_sha256"]}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--venue", required=True, choices=["binance"])
    ap.add_argument("--symbol", required=True)
    ap.add_argument("--bin", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "exchange-connectors"), help="installed runtime executable")
    ap.add_argument("--out", required=True)
    ap.add_argument("--policy", required=True, help="release live policy JSON")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--check-upgrade", action="store_true", help="validate an existing instance offline")
    mode.add_argument("--apply-upgrade", metavar="DIGEST_PAIR", help="publish the checked config while stopped")
    a = ap.parse_args(argv)
    try:
        out = os.path.abspath(a.out)
        if a.check_upgrade or a.apply_upgrade is not None:
            print(upgrade(a, out))
            return 0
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
