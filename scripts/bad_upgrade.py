#!/usr/bin/env python3
"""Twin demo: an upgrade that succeeds, and breaks the contracts that rely on it.

Runs against a Twin forked from mainnet; `make upgrade-demo` starts one on the
recorded fork in demo/ and calls this. Every step happens on the Twin. Nothing
is sent to mainnet.

1. Before: the price of XLM through Blend's oracle, and a real borrower who can
   take some of their collateral out.
2. The upgrade, with the wrong code: it fails without the oracle admin's
   authorization, then succeeds as the admin.
3. After: Blend gets no price, and the same borrower's withdrawal fails.
4. twin_revert, and both work again.

It stops with an error if any step does not go that way. The helpers, and what
this needs, are in scripts/price_drop.py.
"""

import json
import os

from price_drop import (BORROWERS, ORACLE, POOLS, REFLECTOR, TWIN_HOME, XLM, CallFailed,
                        instance_storage, ledger_key, price, read, rpc, send_for, short,
                        signed_for, stellar, step)

POOL, BORROWER = BORROWERS[0]
TAKE_OUT = 1_000  # XLM
WITHDRAW_COLLATERAL = 3  # Blend's request type


def code_hash(contract):
    """The hash of the Wasm code `contract` runs."""
    key = ledger_key({"contract_data": {"contract": contract, "key": "ledger_key_contract_instance",
                                        "durability": "persistent"}})
    entry = rpc("getLedgerEntries", {"keys": [key]})["entries"][0]["xdr"]
    data, _ = stellar(["xdr", "decode", "--type", "LedgerEntryData", "--input", "single-base64"],
                      entry)
    return json.loads(data)["contract_data"]["val"]["contract_instance"]["executable"]["wasm"]


def works(action):
    """Whether a call goes through, and its result or the contract host's error."""
    try:
        return True, action()
    except CallFailed as e:
        return False, str(e).split("HostError: ")[-1]


def take_out():
    """Simulates the borrower taking some of their XLM collateral out of Blend."""
    request = {"address": XLM, "amount": str(TAKE_OUT * 10**7), "request_type": WITHDRAW_COLLATERAL}
    return read(POOL, "submit", ("from", BORROWER), ("spender", BORROWER), ("to", BORROWER),
                ("requests", [request]))


def check(expected):
    """Reads the price and tries the withdrawal. Both must go as `expected`."""
    priced, result = works(lambda: price(XLM))
    print("  XLM price from Blend's oracle: %s" % (
        "${:.4f}".format(result / 1e7) if priced else "none, %s" % result))
    taken, result = works(take_out)
    print("  borrower {} takes {:,} XLM out of {}: {}".format(
        short(BORROWER), TAKE_OUT, POOLS[POOL], "works" if taken else "fails, %s" % result))
    if (priced, taken) != (expected, expected):
        raise SystemExit("expected both to %s" % ("work" if expected else "fail"))


def main():
    accounts = json.load(open(os.path.join(TWIN_HOME, "dev-accounts.json")))
    stellar(["keys", "add", "whale", "--secret-key"], accounts[0]["secret"])
    print("\nEverything below happens on this Twin only. Its transaction hashes are"
          " not on any public network.")

    step("Before: Blend's main pool, on the recorded state of mainnet")
    check(True)

    snapshot = rpc("twin_snapshot")["id"]
    print("\n  twin_snapshot -> %s (taken before the upgrade)" % snapshot)

    step("Upgrading the price oracle, with the wrong code")
    admin = instance_storage(REFLECTOR)[json.dumps({"string": "admin"})]["address"]
    wrong = code_hash(ORACLE)
    print("  the oracle %s runs code %s…" % (short(REFLECTOR), code_hash(REFLECTOR)[:8]))
    print("  the upgrade names code %s…, which belongs to another contract" % wrong[:8])
    upgrade = (REFLECTOR, "whale", "update_contract", ("wasm_hash", wrong))
    tx = rpc("sendTransaction", {"transaction": signed_for(*upgrade)})["hash"]
    status = rpc("getTransaction", {"hash": tx})["status"]
    if status != "FAILED" or "Error(Auth" not in rpc("twin_trace", {"hash": tx})["text"]:
        raise SystemExit("the admin's authorization was not asked for: %s, tx %s" % (status, tx))
    print("  without the admin's authorization: %s" % status)
    rpc("twin_impersonate", {"address": admin})
    tx = send_for(*upgrade)
    rpc("twin_stopImpersonating", {"address": admin})
    status = rpc("getTransaction", {"hash": tx})["status"]
    print("  as the oracle's admin, %s: %s" % (short(admin), status))
    if status != "SUCCESS" or code_hash(REFLECTOR) != wrong:
        raise SystemExit("the upgrade was not applied")

    step("After: the upgrade succeeded, and Blend has no price for XLM")
    check(False)

    step("twin_revert %s: back to before the upgrade" % snapshot)
    rpc("twin_revert", {"id": snapshot})
    check(True)


if __name__ == "__main__":
    try:
        main()
    except CallFailed as e:
        raise SystemExit("stellar CLI: %s" % e)
