#!/usr/bin/env python3
"""Twin demo: an emergency stop, practised as an admin that is a contract.

Runs against a Twin forked from mainnet; `make pause-demo` starts one on the
recorded fork in demo/blend-pool.json.gz and calls this. Every step happens on
the Twin. Nothing is sent to mainnet.

The admin of Blend's main pool is a contract, so there is no key that could
sign for it, even in a test.

1. Before: a user deposits 1,000 XLM in the pool.
2. The pause: it fails without the admin's authorization, then succeeds as the
   admin.
3. After: the pool takes no new deposit, and the user can still take the
   1,000 XLM out.
4. twin_revert, and the pool takes deposits again.

It stops with an error if any step does not go that way. The helpers, and what
this needs, are in scripts/price_drop.py.
"""

import json
import os

from bad_upgrade import works
from price_drop import (BORROWERS, POOLS, TWIN_HOME, XLM, CallFailed, instance_storage, read, rpc,
                        send, send_for, short, signed_for, stellar, step)

POOL = BORROWERS[0][0]
AMOUNT = 1_000  # XLM
# Blend's request types.
DEPOSIT, TAKE_OUT = 2, 3
ACTIVE = (0, 1)  # the pool statuses in which everything works
FROZEN = 4  # the status an admin sets to stop deposits and loans


def submit(request_type):
    """The user's call to the pool: a deposit, or taking one out."""
    request = {"address": XLM, "amount": str(AMOUNT * 10**7), "request_type": request_type}
    return (POOL, "submit", ("from", "user"), ("spender", "user"), ("to", "user"),
            ("requests", [request]))


def simulate(request_type):
    pool, fn, *args = submit(request_type)
    return read(pool, fn, *args, source="user")


def check(label, request_type, expected):
    """Tries a call without sending it. It must go as `expected`."""
    done, result = works(lambda: simulate(request_type))
    print("  the user %s: %s" % (label, "works" if done else "fails, %s" % result))
    if done != expected:
        raise SystemExit("expected it to %s" % ("work" if expected else "fail"))


def status():
    return read(POOL, "get_config", source="user")["status"]


def main():
    accounts = json.load(open(os.path.join(TWIN_HOME, "dev-accounts.json")))
    stellar(["keys", "add", "user", "--secret-key"], accounts[0]["secret"])
    print("\nEverything below happens on this Twin only. Its transaction hashes are"
          " not on any public network.")

    step("Before: a user deposits {:,} XLM in Blend's main pool".format(AMOUNT))
    now = status()
    print("  %s, %s: status %d" % (POOLS[POOL], short(POOL), now))
    if now not in ACTIVE:
        raise SystemExit("the pool was not active at this fork")
    pool, fn, *args = submit(DEPOSIT)
    print("  deposited: tx %s" % send(pool, "user", fn, *args))

    snapshot = rpc("twin_snapshot")["id"]
    print("\n  twin_snapshot -> %s (taken before the pause)" % snapshot)

    step("Pausing the pool, as its admin")
    admin = instance_storage(POOL)[json.dumps({"symbol": "Admin"})]["address"]
    if not admin.startswith("C"):
        raise SystemExit("the pool's admin is not a contract any more: %s" % admin)
    print("  the admin, %s, is a contract: no key can sign for it" % short(admin))
    pause = (POOL, "user", "set_status", ("pool_status", str(FROZEN)))
    tx = rpc("sendTransaction", {"transaction": signed_for(*pause)})["hash"]
    result = rpc("getTransaction", {"hash": tx})["status"]
    if result != "FAILED" or "Error(Auth" not in rpc("twin_trace", {"hash": tx})["text"]:
        raise SystemExit("the admin's authorization was not asked for: %s, tx %s" % (result, tx))
    print("  without the admin's authorization: %s" % result)
    rpc("twin_impersonate", {"address": admin})
    tx = send_for(*pause)
    rpc("twin_stopImpersonating", {"address": admin})
    result = rpc("getTransaction", {"hash": tx})["status"]
    print("  as the admin: %s, and the pool's status is %d" % (result, status()))
    if result != "SUCCESS" or status() != FROZEN:
        raise SystemExit("the pool was not paused")

    step("After: no new deposits, and users can still leave")
    check("deposits {:,} XLM more".format(AMOUNT), DEPOSIT, False)
    check("takes the {:,} XLM out".format(AMOUNT), TAKE_OUT, True)

    step("twin_revert %s: back to before the pause" % snapshot)
    rpc("twin_revert", {"id": snapshot})
    check("deposits {:,} XLM more".format(AMOUNT), DEPOSIT, True)


if __name__ == "__main__":
    try:
        main()
    except CallFailed as e:
        raise SystemExit("stellar CLI: %s" % e)
