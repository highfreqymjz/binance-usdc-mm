#!/usr/bin/env python3
"""Carry the reviewed Live policy of a closed instance into a fresh instance.

usage: mm-mkpolicy.py --from-config OLD_INSTANCE/config.json
                      --deployment NEW_DEPLOYMENT
                      --operating-start-not-before-ns START
                      --expires-ns T --disposal-cutoff-ns T_G
                      --account-product-access-confirmed
                      --dedicated-account-equity-confirmed
                      --command-key ed25519|hmac
                      --out POLICY.json

--command-key: ed25519 when the account already has an authorized Ed25519
API key (preferred: the ws-fapi command connection logs on once with
session.logon); hmac only without one. No key is created, changed or read.

A fresh instance uses dedicated-account operating equity and an empty WAL.
The previous release retains its historical accounting and recovery semantics.
Supply the approved operating start, T and T_g in absolute nanoseconds.
The output supplies --live-policy to mm-mkconfig.py for live account checks.

The source config is read only. Credentials are never read: they live in
/etc/mm/INSTANCE.env, not in the config.
"""
import argparse
import json
import math
import os
import re
import sys
import time

U64 = 2 ** 64 - 1
# Review note of an hmac command key: an authorized Ed25519 key, if the
# account already has one, is preferred (session.logon).
COMMAND_KEY_HMAC_NOTE = ("command_key hmac: confirm this account has no already authorized Ed25519 API key; "
                         "an existing authorized Ed25519 key is preferred (--command-key ed25519, one "
                         "session.logon per ws-fapi connection). No key is created or changed for this.")


class Refused(Exception):
    pass


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise Refused(f"duplicate JSON field: {key}")
        value[key] = item
    return value


CURRENT_OPERATING = ("risk_preference", "request_price", "capital_seconds_price",
                     "operating_stress")


def finite_weight(value, name):
    """An approved weight: a finite nonnegative number (JSON Infinity/NaN refused)."""
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise Refused("%s must be a finite nonnegative number, got %r" % (name, value))
    return float(value)


def operating_from(old, notes):
    """Carry only explicitly recorded preference and resource weights."""
    if not isinstance(old, dict):
        raise Refused("source operating authorization is not an object")
    if "risk_preference" in old:
        old = dict(old)
        if "review_seconds" in old:
            notes.append("review_seconds = %r not carried: #727 removed it from the operating "
                         "authorization; it is not an authorized number" % old.pop("review_seconds"))
        unknown = sorted(set(old) - set(CURRENT_OPERATING))
        if unknown:
            raise Refused("source operating authorization has unknown fields: %s" % ", ".join(unknown))
        preference = old["risk_preference"]
        if not isinstance(preference, dict):
            raise Refused("source risk_preference is not an object")
        if preference.get("basis") == "absolute":
            finite_weight(preference.get("mu"), "risk_preference.mu")
        elif preference.get("basis") == "relative":
            finite_weight(preference.get("gamma"), "risk_preference.gamma")
        else:
            raise Refused("source risk_preference has an unknown basis")
        finite_weight(old.get("request_price"), "request_price")
        finite_weight(old.get("capital_seconds_price"), "capital_seconds_price")
        if old.get("operating_stress") is not None:
            stress = dict(old["operating_stress"])
            stress.pop("maximum_incremental_loss_product_atoms", None)
            old["operating_stress"] = stress
        return old
    raise Refused("source must record approved risk_preference, request_price and capital_seconds_price")



def policy_from(config, deployment, start_ns, expires_ns, cutoff_ns, command_key, notes=None):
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
    notes = [] if notes is None else notes
    for field in ("maximum_loss_product_atoms", "loss_reference_equity_product_atoms",
                  "max_absolute_quantity_atoms", "max_gross_quantity_atoms", "protected_product_atoms"):
        mandate.pop(field, None)
    mandate["capital_authorization"] = "dedicated_account_equity"
    mandate["operating"] = operating_from(mandate["operating"], notes)
    mandate["operating_start_not_before_ns"] = start_ns
    mandate["expires_ns"] = expires_ns
    mandate["disposal_cutoff_ns"] = cutoff_ns
    return {
        "deployment": deployment,
        "account": contract["identity"]["account"],
        "account_inception_ms": config["execution"]["recovery"]["inception_ms"],
        "account_product_access_confirmed": True,
        "account_policy": {"leverage": 5, "margin_mode": "isolated",
                           "position_mode": "one_way", "auto_add_margin": False},
        "capabilities": contract["capabilities"],
        "mandate": mandate,
        "money_decimals": contract["money_decimals"],
        "quantity_decimals": contract["limits"]["units"]["quantity_decimals"],
        "fee_rounding_scale": contract["fee_schedule"]["rounding_scale"],
        "command_key": command_key,
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--from-config", required=True)
    ap.add_argument("--deployment", required=True)
    ap.add_argument("--operating-start-not-before-ns", required=True, type=int)
    ap.add_argument("--expires-ns", required=True, type=int)
    ap.add_argument("--disposal-cutoff-ns", required=True, type=int)
    ap.add_argument("--account-product-access-confirmed", action="store_true")
    ap.add_argument("--dedicated-account-equity-confirmed", action="store_true")
    # The key type the ws-fapi command connection signs with (a type only;
    # the key itself is provisioned in the instance environment).
    # Selection (final design R4 closing line 12): an already authorized
    # Ed25519 key of this account is preferred (ed25519: one session.logon
    # per connection, later commands unsigned, timestamp/recvWindow kept);
    # hmac only when the account has no authorized Ed25519 key. The approver
    # declares which: this tool never creates, changes or reads a key, and
    # never opens a key file or the instance environment to find out.
    ap.add_argument("--command-key", required=True, choices=("hmac", "ed25519"),
                    help="ed25519 when an authorized Ed25519 key of this account already exists "
                         "(preferred: session.logon); hmac only without one. No key is created, "
                         "changed or read.")
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    try:
        if not a.dedicated_account_equity_confirmed:
            raise Refused("the approver must designate the account's equity for SOLUSDC")
        if not a.account_product_access_confirmed:
            raise Refused("the approver must confirm account product access again")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", a.deployment):
            raise Refused("invalid deployment identity")
        with open(a.from_config, "rb") as source:
            raw = source.read(16 * 1024 * 1024 + 1)
        if len(raw) > 16 * 1024 * 1024:
            raise Refused("source config is too large")
        config = json.loads(raw, object_pairs_hook=unique_object)
        notes = []
        if a.command_key == "hmac":
            notes.append(COMMAND_KEY_HMAC_NOTE)
        policy = policy_from(config, a.deployment, a.operating_start_not_before_ns,
                             a.expires_ns, a.disposal_cutoff_ns, a.command_key, notes)
        fd = os.open(a.out, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o640)
        with os.fdopen(fd, "w") as output:
            json.dump(policy, output, indent=1)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        for note in notes:
            print("mm-mkpolicy: review: %s" % note, file=sys.stderr)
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
