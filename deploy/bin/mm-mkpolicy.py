#!/usr/bin/env python3
"""Carry the reviewed Live policy of a closed instance into a fresh instance.

usage: mm-mkpolicy.py --from-config OLD_INSTANCE/config.json
                      --deployment NEW_DEPLOYMENT
                      --operating-start-not-before-ns START
                      --expires-ns T --disposal-cutoff-ns T_G
                      --account-product-access-confirmed
                      --out POLICY.json

A fresh instance starts with an empty Core WAL; the capital, loss anchor,
leverage, margin, exit and operating authorization stay exactly as reviewed
(only the retired fixed sample gate minimum_window_fills is dropped).
Only the deployment identity, the operating start and the operating and
disposal deadlines (final design §16.1, deploy/README.md "Execution 启动授权文件")
are new; all three times are absolute nanoseconds given by the approver: this
tool derives no time, amount or rate. The consumed loss of the closed
instance lives in its WAL and does not carry over (docs/OPERATIONS.md). The result is the --live-policy input of mm-mkconfig.py,
which reads the account again and refuses settings that differ.

The source config is read only. Credentials are never read: they live in
/etc/mm/INSTANCE.env, not in the config.
"""
import argparse
import json
import os
import re
import sys
import time

U64 = 2 ** 64 - 1


class Refused(Exception):
    pass


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise Refused(f"duplicate JSON field: {key}")
        value[key] = item
    return value


def policy_from(config, deployment, start_ns, expires_ns, cutoff_ns):
    binding, core = config["binding"], config["core"]
    contract = core["contract"]
    if binding["contract"] != contract:
        raise Refused("binding and core contracts differ in the source config")
    if binding.get("environment") != "live" or not isinstance(config.get("execution"), dict):
        raise Refused("source is not a Live execution config")
    if deployment == binding["deployment"]:
        raise Refused("a fresh instance needs a new deployment identity")
    mandate = dict(core["mandate"])
    if not mandate.get("operating"):
        raise Refused("source mandate carries no operating authorization")
    if not time.time_ns() <= start_ns < expires_ns <= cutoff_ns <= U64:
        raise Refused("times must satisfy now <= start < T <= T_g")
    # Fields R3 retired from the operating authorization (#410, final
    # design §16.2: fixed sample gates). Only these are dropped; every
    # limit, rate and price stays exactly as reviewed.
    operating = dict(mandate["operating"])
    for retired in ("minimum_window_fills",):
        operating.pop(retired, None)
    mandate["operating"] = operating
    mandate["operating_start_not_before_ns"] = start_ns
    mandate["expires_ns"] = expires_ns
    mandate["disposal_cutoff_ns"] = cutoff_ns
    return {
        "deployment": deployment,
        "account": contract["identity"]["account"],
        "account_inception_ms": config["execution"]["recovery"]["inception_ms"],
        "account_product_access_confirmed": True,
        "account_policy": contract["account_policy"],
        "capabilities": contract["capabilities"],
        "mandate": mandate,
        "money_decimals": contract["money_decimals"],
        "quantity_decimals": contract["limits"]["units"]["quantity_decimals"],
        "fee_rounding_scale": contract["fee_schedule"]["rounding_scale"],
        "exit_reserve_numerator": contract["exit_reserve_numerator"],
        "exit_reserve_denominator": contract["exit_reserve_denominator"],
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--from-config", required=True)
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--operating-start-not-before-ns", required=True, type=int)
    ap.add_argument("--expires-ns", required=True, type=int)
    ap.add_argument("--disposal-cutoff-ns", required=True, type=int)
    ap.add_argument("--account-product-access-confirmed", action="store_true")
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    try:
        if not a.account_product_access_confirmed:
            raise Refused("the approver must confirm account product access again")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", a.deployment):
            raise Refused("invalid deployment identity")
        with open(a.from_config, "rb") as source:
            raw = source.read(16 * 1024 * 1024 + 1)
        if len(raw) > 16 * 1024 * 1024:
            raise Refused("source config is too large")
        config = json.loads(raw, object_pairs_hook=unique_object)
        policy = policy_from(config, a.deployment, a.operating_start_not_before_ns,
                             a.expires_ns, a.disposal_cutoff_ns)
        fd = os.open(a.out, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o640)
        with os.fdopen(fd, "w") as output:
            json.dump(policy, output, indent=1)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        print(a.out)
    except Refused as e:
        print("mm-mkpolicy: refused: %s" % e, file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError, TypeError) as e:
        print("mm-mkpolicy: error: %s: %s" % (type(e).__name__, e), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
