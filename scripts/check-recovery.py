#!/usr/bin/env python3
"""Checks that Twin serves entries as they were at the fork, even after mainnet changes them.

Run it right after starting a Twin. It
  1. picks entries mainnet changes often (from the meta of recent ledgers),
  2. reads them from mainnet itself and keeps the ones not changed since the fork,
  3. waits until mainnet has changed some of them,
  4. reads those through Twin, which has not seen them before, and compares
     Twin's answer with what it read from mainnet in step 2.

Needs the Stellar CLI (to decode XDR) and python3.
"""

import argparse
import collections
import json
import subprocess
import sys
import time
import urllib.request


def rpc(url, method, params=None):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}).encode()
    headers = {"Content-Type": "application/json", "User-Agent": "stellar-twin-compare"}
    with urllib.request.urlopen(urllib.request.Request(url, body, headers), timeout=60) as r:
        reply = json.load(r)
    if "error" in reply:
        sys.exit(f"{method} failed: {reply['error']}")
    return reply["result"]


def xdr(command, kind, value, *options):
    out = subprocess.run(
        ["stellar", "xdr", command, "--type", kind, *options],
        input=value.encode(), stdout=subprocess.PIPE, check=True)
    return out.stdout.decode().strip()


def decode(kind, value):
    return json.loads(xdr("decode", kind, value, "--output", "json"))


def changes_in(node):
    """Every list of ledger entry changes anywhere in decoded meta."""
    if isinstance(node, dict):
        for value in node.values():
            yield from changes_in(value)
    elif isinstance(node, list):
        for item in node:
            if isinstance(item, dict) and len(item) == 1 and ("updated" in item or "removed" in item):
                yield item
            else:
                yield from changes_in(item)


def key_of(entry):
    """The ledger key of an entry, in the CLI's JSON."""
    (kind, data), = entry["data"].items()
    fields = {
        "account": ["account_id"],
        "trustline": ["account_id", "asset"],
        "offer": ["seller_id", "offer_id"],
        "liquidity_pool": ["liquidity_pool_id"],
        "contract_data": ["contract", "key", "durability"],
    }.get(kind)
    return {kind: {f: data[f] for f in fields}} if fields else None


def busy_keys(mainnet, ledgers, per_kind):
    """The keys changed most often in the last few ledgers, some of each kind."""
    latest = rpc(mainnet, "getHealth")["latestLedger"]
    page = rpc(mainnet, "getLedgers", {"startLedger": latest - ledgers + 1, "pagination": {"limit": ledgers}})
    counts = collections.Counter()
    for ledger in page["ledgers"]:
        for change in changes_in(decode("LedgerCloseMeta", ledger["metadataXdr"])):
            if "updated" in change:
                key = key_of(change["updated"])
                if key:
                    counts[json.dumps(key)] += 1
    picked = collections.defaultdict(list)
    for key, _ in counts.most_common():
        kind = next(iter(json.loads(key)))
        if len(picked[kind]) < per_kind:
            picked[kind].append(key)
    return [k for keys in picked.values() for k in keys]


def entries(url, keys):
    found = {}
    for i in range(0, len(keys), 200):
        for e in rpc(url, "getLedgerEntries", {"keys": keys[i:i + 200]}).get("entries") or []:
            found[e["key"]] = e
    return found


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--twin", default="http://127.0.0.1:8000")
    ap.add_argument("--mainnet", default="https://mainnet.sorobanrpc.com")
    ap.add_argument("--changed", type=int, default=20, help="entries to wait for (default 20)")
    ap.add_argument("--timeout", type=int, default=120, help="seconds to wait for them")
    args = ap.parse_args()

    fork = rpc(args.twin, "twin_info")["forkLedger"]
    names = busy_keys(args.mainnet, 4, 60)
    name_of = {xdr("encode", "LedgerKey", name): name for name in names}
    at_fork = {k: e for k, e in entries(args.mainnet, list(name_of)).items() if e["lastModifiedLedgerSeq"] <= fork}
    print(f"fork ledger {fork}: {len(at_fork)} busy entries read from mainnet while unchanged since the fork")

    deadline = time.time() + args.timeout
    while True:
        now = entries(args.mainnet, list(at_fork))
        changed = [k for k in at_fork if k not in now or now[k]["lastModifiedLedgerSeq"] > fork]
        if len(changed) >= args.changed or time.time() > deadline:
            break
        time.sleep(5)
    if not changed:
        sys.exit("mainnet changed none of them in time; try again")
    print(f"mainnet has changed {len(changed)} of them since")

    served = entries(args.twin, changed)
    wrong, marks, kinds = [], collections.Counter(), collections.Counter()
    for key in changed:
        want, got = at_fork[key], served.get(key)
        kind = next(iter(json.loads(name_of[key])))
        marks[got["twinMark"] if got else "missing"] += 1
        # Twin adds its replay offset to account sequence numbers, so accounts
        # are compared without them.
        fields = ["xdr", "lastModifiedLedgerSeq", "liveUntilLedgerSeq"]
        same = got is not None
        if same and kind == "account":
            a, b = (decode("LedgerEntryData", e["xdr"])["account"] for e in (want, got))
            offset = int(b.pop("seq_num")) - int(a.pop("seq_num"))
            same = a == b and offset in (0, 10**18)
            fields = fields[1:]
        same = same and all(want.get(f) == got.get(f) for f in fields)
        kinds[kind, "same" if same else "DIFFERENT"] += 1
        if not same:
            wrong.append(name_of[key])
    print("Twin's answers:", ", ".join(f"{n} {m}" for m, n in marks.items()))
    for (kind, result), n in sorted(kinds.items()):
        print(f"  {kind}: {n} {result} as mainnet at the fork")
    for name in wrong:
        print("  DIFFERENT:", name)
    sys.exit(1 if wrong else 0)


if __name__ == "__main__":
    main()
