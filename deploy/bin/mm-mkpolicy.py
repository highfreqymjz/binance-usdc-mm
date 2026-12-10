#!/usr/bin/env python3
"""Carry the reviewed Live policy of a closed instance into a fresh instance.

usage: mm-mkpolicy.py --from-config OLD_INSTANCE/config.json
                      --deployment NEW_DEPLOYMENT
                      --operating-start-not-before-ns START
                      --expires-ns T --disposal-cutoff-ns T_G
                      --account-product-access-confirmed
                      --command-key ed25519|hmac
                      --out POLICY.json

--command-key: ed25519 when the account already has an authorized Ed25519
API key (preferred: the ws-fapi command connection logs on once with
session.logon); hmac only without one. No key is created, changed or read.

A fresh instance starts with an empty Core WAL; the capital, loss anchor,
leverage, margin, exit and operating authorization stay exactly as reviewed.
An operating authorization of the retired multiplier controller is written in
the current structure (absolute mu = its initial risk multiplier, both nu
weights 0, no relative gamma); its capital and request rate limits and its
review_seconds (removed by #727) are not carried, and the tool asks the
maintainer to confirm the hard limits.
Only the deployment identity, the operating start and the operating and
disposal deadlines (deploy/README.md "Execution 启动授权文件")
are new; all three times are absolute nanoseconds given by the approver: this
tool derives no time, amount or rate. The old WAL retains consumed-loss
evidence. Before activation, reconcile used authorization and prove that the
new configuration preserves the remaining allowance, or obtain explicitly
approved replacement authorization (docs/OPERATIONS.md). The result is the
--live-policy input of mm-mkconfig.py, which checks the actual account.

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


# Operating fields of the retired multiplier controller (#714). They are not
# carried; `capital_limit` and `request_rate_limit` were rates the controller
# priced, not hard limits, and leave the policy with it.
RETIRED_OPERATING = ("minimum_profit_rate", "running_risk_rate_limit", "request_rate_limit",
                     "capital_limit", "risk_multiplier_step", "request_multiplier_step",
                     "capital_multiplier_step", "risk_multiplier_cap", "request_multiplier_cap",
                     "capital_multiplier_cap", "maximum_multiplier_step", "signal_noise_floor",
                     "initial_risk_multiplier", "evidence_window_seconds",
                     # #727: the review horizon left the authorization (not a weight).
                     "review_seconds")
CURRENT_OPERATING = ("risk_preference", "request_price", "capital_seconds_price",
                     "operating_stress")


def finite_weight(value, name):
    """An approved weight: a finite nonnegative number (JSON Infinity/NaN refused)."""
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise Refused("%s must be a finite nonnegative number, got %r" % (name, value))
    return float(value)


def capital_note(mandate):
    """Where the authorized capital sits: mandate.capital_authorization."""
    capital = mandate.get("capital_authorization")
    if isinstance(capital, dict) and capital.get("basis") == "dedicated_amount":
        meaning = "a dedicated cap of %r product atoms" % capital.get("limit_product_atoms")
    elif isinstance(capital, dict) and capital.get("basis") == "account_equity":
        meaning = "account_equity: no dedicated cap, operating capital follows reconciled account equity"
    else:
        meaning = "unrecognized"
    return "mandate.capital_authorization = %s (%s)" % (json.dumps(capital, sort_keys=True), meaning)


def operating_from(old, mandate, notes):
    """The operating authorization in the current structure (final design §2:
    r = D_X - mu R_X - nu_req c_req - nu_cap c_cap). A source already in that
    structure is carried unchanged. A source of the retired multiplier
    controller becomes an absolute mu equal to its approved initial risk
    multiplier, with both nu weights zero: no relative gamma is generated and
    no authorized number is changed."""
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
        return dict(old)
    unknown = sorted(set(old) - set(RETIRED_OPERATING) - set(CURRENT_OPERATING))
    if unknown:
        raise Refused("source operating authorization has unknown fields: %s" % ", ".join(unknown))
    mu = finite_weight(old.get("initial_risk_multiplier"), "initial_risk_multiplier (mu)")
    operating = {
        "risk_preference": {"basis": "absolute", "mu": mu},
        "request_price": 0.0,
        "capital_seconds_price": 0.0,
    }
    if old.get("operating_stress") is not None:
        operating["operating_stress"] = old["operating_stress"]
    dropped = {key: old[key] for key in ("capital_limit", "request_rate_limit") if key in old}
    notes.append("operating authorization converted from the retired multiplier controller: "
                 "mu = initial_risk_multiplier = %r, request_price = 0, capital_seconds_price = 0"
                 % mu)
    notes.append("not carried (controller rates, not hard limits): %s. The maintainer must "
                 "confirm that the authorized capital (50 USDC) is bounded by a hard limit: %s; "
                 "mandate.maximum_loss_product_atoms = %r; mandate.protected_product_atoms = %r"
                 % (json.dumps(dropped, sort_keys=True), capital_note(mandate),
                    mandate.get("maximum_loss_product_atoms"), mandate.get("protected_product_atoms")))
    return operating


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
    mandate["operating"] = operating_from(mandate["operating"], mandate, notes)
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
